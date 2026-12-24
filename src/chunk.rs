//! Pure-Rust Content-Defined Chunking (FastCDC Gear hash) + LZ4 block codec with adaptive raw fallback.
//!
//! Designed for constant O(1) memory streaming on multi-GiB Unity assets with zero external dependencies:
//! - FastCDC (min 256 KiB, avg 1 MiB, max 4 MiB) deduplicates both in-place and byte-shifted edits.
//! - LZ4 block compression shrinks compressible PSD/FBX/YAML assets at high speed, while incompressible
//!   PNG/JPG/audio chunks automatically fall back to raw storage (0% expansion, 0 decompression cost).
//! - Self-describing 16-byte chunk frame (`LMCH` magic + version + codec + raw_len) enables strict
//!   integrity verification against bit flips, truncation, and length mismatches.

use crate::error::{ErrorCode, HistoryError, Result, Stage};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

pub const MIN_CHUNK_SIZE: usize = 256 * 1024; // 256 KiB
pub const AVG_CHUNK_SIZE: usize = 1024 * 1024; // 1 MiB
pub const MAX_CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4 MiB

// FastCDC normalized chunking masks for 1 MiB average (20 bits):
// FASTCDC_MASK_S has 21 set bits (tighter before AVG_CHUNK_SIZE);
// FASTCDC_MASK_L has 19 set bits (looser after AVG_CHUNK_SIZE).
const FASTCDC_MASK_S: u64 = 0x0000_0000_001F_FFFF; // 21 bits (1 in 2 MiB before avg)
const FASTCDC_MASK_L: u64 = 0x0000_0000_0007_FFFF; // 19 bits (1 in 512 KiB after avg)

const FRAME_MAGIC: &[u8; 4] = b"LMCH";
const FRAME_VERSION: u8 = 1;
const CODEC_RAW: u8 = 0;
const CODEC_LZ4: u8 = 1;
const FRAME_HEADER_LEN: usize = 16;

fn gear_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u64; 256];
        // Deterministic SplitMix64 table (identical across all platforms/architectures).
        let mut x = 0x243F_6A88_85A3_08D3u64;
        for slot in &mut table {
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *slot = z ^ (z >> 31);
        }
        table
    })
}

/// Find the next FastCDC cut point in `data` (returns chunk length in `1..=data.len()`).
pub fn find_fastcdc_cut(data: &[u8]) -> usize {
    let n = data.len();
    if n <= MIN_CHUNK_SIZE {
        return n;
    }
    let table = gear_table();
    let max_pos = n.min(MAX_CHUNK_SIZE);
    let mid_pos = max_pos.min(AVG_CHUNK_SIZE);
    let mut fp: u64 = 0;
    let mut i = MIN_CHUNK_SIZE;

    // Phase 1: tighter mask between MIN_CHUNK_SIZE and AVG_CHUNK_SIZE.
    while i < mid_pos {
        fp = (fp << 1).wrapping_add(table[data[i] as usize]);
        if (fp & FASTCDC_MASK_S) == 0 {
            return i + 1;
        }
        i += 1;
    }
    // Phase 2: looser mask between AVG_CHUNK_SIZE and MAX_CHUNK_SIZE.
    while i < max_pos {
        fp = (fp << 1).wrapping_add(table[data[i] as usize]);
        if (fp & FASTCDC_MASK_L) == 0 {
            return i + 1;
        }
        i += 1;
    }
    max_pos
}

/// Stream a file through FastCDC in constant O(1) memory (`MAX_CHUNK_SIZE * 2` = 8 MiB buffer),
/// invoking `on_chunk(chunk_bytes)` for every content-defined chunk in order.
pub fn chunk_file_stream(
    path: &Path,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<u64> {
    let mut file = File::open(path).map_err(|e| HistoryError::io(Stage::Capture, path, e))?;
    let mut buf = vec![0u8; MAX_CHUNK_SIZE * 2];
    let mut filled = 0usize;
    let mut eof = false;
    let mut total_bytes = 0u64;

    loop {
        while !eof && filled < MAX_CHUNK_SIZE {
            let n = file
                .read(&mut buf[filled..])
                .map_err(|e| HistoryError::io(Stage::Capture, path, e))?;
            if n == 0 {
                eof = true;
            } else {
                filled += n;
            }
        }
        if filled == 0 {
            break;
        }
        let cut = if eof && filled <= MIN_CHUNK_SIZE {
            filled
        } else {
            find_fastcdc_cut(&buf[..filled])
        };
        on_chunk(&buf[..cut])?;
        total_bytes += cut as u64;
        let rem = filled - cut;
        if rem > 0 {
            buf.copy_within(cut..filled, 0);
        }
        filled = rem;
        if eof && filled == 0 {
            break;
        }
    }
    Ok(total_bytes)
}

/// Encode raw chunk bytes into a self-describing `LMCH` frame (LZ4 when savings >= 8%, else Raw).
pub fn encode_chunk_frame(raw: &[u8]) -> Vec<u8> {
    let mut use_lz4 = false;
    let mut compressed = Vec::new();
    if raw.len() >= 1024 {
        let candidate = lz4_compress_block(raw);
        // Require at least ~8% net savings before choosing LZ4 so incompressible PNGs stay Raw.
        if candidate.len() + FRAME_HEADER_LEN < (raw.len() * 92) / 100 {
            compressed = candidate;
            use_lz4 = true;
        }
    }
    let payload = if use_lz4 { compressed.as_slice() } else { raw };
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(FRAME_MAGIC);
    out.push(FRAME_VERSION);
    out.push(if use_lz4 { CODEC_LZ4 } else { CODEC_RAW });
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode and validate a self-describing `LMCH` chunk frame against `expected_raw_len`.
pub fn decode_chunk_frame(frame: &[u8], expected_raw_len: u64) -> Result<Vec<u8>> {
    if frame.len() < FRAME_HEADER_LEN || &frame[0..4] != FRAME_MAGIC {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            "チャンクヘッダーが不正です",
            false,
            &["原本を再検証する"],
        ));
    }
    let version = frame[4];
    let codec = frame[5];
    let reserved = u16::from_le_bytes([frame[6], frame[7]]);
    let raw_len = u64::from_le_bytes(frame[8..16].try_into().unwrap());
    if version != FRAME_VERSION || reserved != 0 || raw_len != expected_raw_len {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            "チャンクのバージョンまたはサイズが一致しません",
            false,
            &["原本を再検証する"],
        ));
    }
    if raw_len > (MAX_CHUNK_SIZE as u64) * 2 {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            "チャンクサイズが上限を超えています",
            false,
            &["原本を再検証する"],
        ));
    }
    let payload = &frame[FRAME_HEADER_LEN..];
    match codec {
        CODEC_RAW => {
            if payload.len() as u64 != raw_len {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Verify,
                    "非圧縮チャンクの長さが一致しません",
                    false,
                    &["原本を再検証する"],
                ));
            }
            Ok(payload.to_vec())
        }
        CODEC_LZ4 => lz4_decompress_block(payload, raw_len as usize),
        _ => Err(HistoryError::new(
            ErrorCode::UnsupportedFormat,
            Stage::Verify,
            format!("未対応のチャンク圧縮形式です: {codec}"),
            false,
            &["対応版で開く"],
        )),
    }
}

// ---------------------------------------------------------------------------
// Standard LZ4 Block Compression & Bounds-Checked Decompression (Pure Rust)
// ---------------------------------------------------------------------------

const LZ4_HASH_LOG: usize = 15;
const LZ4_HASH_SIZE: usize = 1 << LZ4_HASH_LOG;
const LZ4_MIN_MATCH: usize = 4;
const LZ4_LAST_LITERALS: usize = 5;
const LZ4_MFLIMIT: usize = 12;
const LZ4_MAX_OFFSET: usize = 65_535;

#[inline]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]])
}

#[inline]
fn lz4_hash(val: u32) -> usize {
    (val.wrapping_mul(2_654_435_761) >> (32 - LZ4_HASH_LOG)) as usize
}

pub fn lz4_compress_block(src: &[u8]) -> Vec<u8> {
    let n = src.len();
    let mut out = Vec::with_capacity(n / 2 + 64);
    if n < LZ4_MFLIMIT {
        write_lz4_literals(&mut out, src);
        return out;
    }

    let mut table = vec![0u32; LZ4_HASH_SIZE];
    let limit = n - LZ4_MFLIMIT;
    let match_limit = n - LZ4_LAST_LITERALS;
    let mut anchor = 0usize;
    let mut ip = 0usize;

    // Seed position 0
    table[lz4_hash(read_u32_le(src, 0))] = 0;
    ip += 1;

    while ip <= limit {
        // Adaptive step accelerates quickly across incompressible PNG/random runs.
        let mut step = 1usize;
        let mut search_misses = 1usize << 6;
        let mut match_pos = 0usize;
        let mut found = false;

        while ip <= limit {
            let val = read_u32_le(src, ip);
            let h = lz4_hash(val);
            let cand = table[h] as usize;
            table[h] = ip as u32;
            if ip > cand && ip - cand <= LZ4_MAX_OFFSET && read_u32_le(src, cand) == val {
                match_pos = cand;
                found = true;
                break;
            }
            ip += step;
            search_misses += 1;
            step = search_misses >> 6;
        }
        if !found {
            break;
        }

        // Extend match forward.
        let mut mlen = LZ4_MIN_MATCH;
        while ip + mlen < match_limit && src[match_pos + mlen] == src[ip + mlen] {
            mlen += 1;
        }

        let lit_len = ip - anchor;
        let offset = (ip - match_pos) as u16;
        let match_extra = mlen - LZ4_MIN_MATCH;

        let token_lit = lit_len.min(15) as u8;
        let token_match = match_extra.min(15) as u8;
        out.push((token_lit << 4) | token_match);

        if lit_len >= 15 {
            write_lz4_length(&mut out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..ip]);
        out.extend_from_slice(&offset.to_le_bytes());
        if match_extra >= 15 {
            write_lz4_length(&mut out, match_extra - 15);
        }

        ip += mlen;
        anchor = ip;
        if ip <= limit {
            table[lz4_hash(read_u32_le(src, ip - 2))] = (ip - 2) as u32;
        }
    }

    // Emit final literals.
    write_lz4_literals(&mut out, &src[anchor..]);
    out
}

fn write_lz4_literals(out: &mut Vec<u8>, lits: &[u8]) {
    let lit_len = lits.len();
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        write_lz4_length(out, lit_len - 15);
    }
    out.extend_from_slice(lits);
}

#[inline]
fn write_lz4_length(out: &mut Vec<u8>, mut rem: usize) {
    while rem >= 255 {
        out.push(255);
        rem -= 255;
    }
    out.push(rem as u8);
}

pub fn lz4_decompress_block(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    let mut ip = 0usize;
    let n = src.len();

    while ip < n {
        let token = src[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= n {
                    return Err(lz4_corrupt("リテラル長が途中で途切れています"));
                }
                let extra = src[ip] as usize;
                ip += 1;
                lit_len = lit_len
                    .checked_add(extra)
                    .ok_or_else(|| lz4_corrupt("リテラル長が溢れました"))?;
                if extra != 255 {
                    break;
                }
            }
        }
        if ip.checked_add(lit_len).is_none_or(|end| end > n)
            || out
                .len()
                .checked_add(lit_len)
                .is_none_or(|end| end > expected_len)
        {
            return Err(lz4_corrupt("リテラル範囲が不正です"));
        }
        out.extend_from_slice(&src[ip..ip + lit_len]);
        ip += lit_len;

        if ip == n {
            break;
        }
        if ip + 2 > n {
            return Err(lz4_corrupt("一致オフセットが不足しています"));
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            return Err(lz4_corrupt("一致オフセットが範囲外です"));
        }

        let mut match_len = (token & 0x0F) as usize + LZ4_MIN_MATCH;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= n {
                    return Err(lz4_corrupt("一致長が途中で途切れています"));
                }
                let extra = src[ip] as usize;
                ip += 1;
                match_len = match_len
                    .checked_add(extra)
                    .ok_or_else(|| lz4_corrupt("一致長が溢れました"))?;
                if extra != 255 {
                    break;
                }
            }
        }
        if out
            .len()
            .checked_add(match_len)
            .is_none_or(|end| end > expected_len)
        {
            return Err(lz4_corrupt("一致展開後の長さが期待値を超えました"));
        }
        let start = out.len() - offset;
        for i in 0..match_len {
            let b = out[start + i];
            out.push(b);
        }
    }

    if out.len() != expected_len {
        return Err(lz4_corrupt("展開後のサイズが一致しません"));
    }
    Ok(out)
}

fn lz4_corrupt(msg: &str) -> HistoryError {
    HistoryError::new(
        ErrorCode::Corrupt,
        Stage::Verify,
        format!("LZ4 チャンク展開に失敗しました: {msg}"),
        false,
        &["原本を再検証する"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::sha256_hex;
    use std::collections::BTreeMap;
    use std::time::Instant;

    #[test]
    fn lz4_and_frame_roundtrip_and_corruption_detection() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            b"short".to_vec(),
            vec![0x41; 100_000],
            (0..200_000usize)
                .map(|i| ((i * 7) ^ (i >> 3)) as u8)
                .collect(),
            {
                let mut s = 0x1234_5678_9ABC_DEF0u64;
                let mut v = vec![0u8; 300_000];
                for c in v.chunks_mut(8) {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    c.copy_from_slice(&s.to_le_bytes()[..c.len()]);
                }
                v
            },
        ];
        for raw in cases {
            let frame = encode_chunk_frame(&raw);
            let decoded = decode_chunk_frame(&frame, raw.len() as u64).unwrap();
            assert_eq!(decoded, raw);

            // Detect length mismatch
            assert!(decode_chunk_frame(&frame, raw.len() as u64 + 1).is_err());
            // Detect truncated frame
            if frame.len() > 1 {
                assert!(decode_chunk_frame(&frame[..frame.len() - 1], raw.len() as u64).is_err());
            }
            // Detect magic corruption
            let mut bad = frame.clone();
            bad[0] ^= 0xFF;
            assert!(decode_chunk_frame(&bad, raw.len() as u64).is_err());
        }
    }

    #[test]
    fn fastcdc_deduplicates_both_inplace_and_byte_shifted_edits() {
        let tmp = tempfile::tempdir().unwrap();
        // Build 8 MiB structured PSD-like file
        let mut orig = vec![0u8; 8 * 1024 * 1024];
        let mut s = 0x9988_7766_5544_3322u64;
        for (idx, chunk) in orig.chunks_mut(64 * 1024).enumerate() {
            if idx % 2 == 0 {
                let p = format!("PSD_LAYER_{idx:04}_RGBA_AABBCCDD");
                let pb = p.as_bytes();
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b = pb[i % pb.len()];
                }
            } else {
                for slot in chunk.chunks_mut(8) {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    slot.copy_from_slice(&s.to_le_bytes());
                }
            }
        }
        let p1 = tmp.path().join("orig.psd");
        std::fs::write(&p1, &orig).unwrap();

        let mut chunks_orig = Vec::new();
        chunk_file_stream(&p1, |c| {
            chunks_orig.push((sha256_hex(c), c.len()));
            Ok(())
        })
        .unwrap();
        let orig_set: std::collections::BTreeSet<String> =
            chunks_orig.iter().map(|(h, _)| h.clone()).collect();

        // Insert 137 bytes near the beginning (shifts ALL subsequent offsets -> fixed chunking gets 0% dedup!)
        let mut shifted = Vec::with_capacity(orig.len() + 137);
        shifted.extend_from_slice(&orig[..100 * 1024]);
        shifted.extend_from_slice(&[0x5Au8; 137]);
        shifted.extend_from_slice(&orig[100 * 1024..]);
        let p2 = tmp.path().join("shifted.psd");
        std::fs::write(&p2, &shifted).unwrap();

        let mut reused_bytes = 0usize;
        chunk_file_stream(&p2, |c| {
            if orig_set.contains(&sha256_hex(c)) {
                reused_bytes += c.len();
            }
            Ok(())
        })
        .unwrap();
        let reuse_ratio = (reused_bytes as f64) / (shifted.len() as f64);
        assert!(
            reuse_ratio > 0.65,
            "FastCDC must deduplicate shifted edits (got reuse_ratio={reuse_ratio:.2})"
        );
    }

    /// Quantitative comparison of storage-reduction options on Unity-like synthetic data:
    /// Option 0 (Raw whole-file) vs Option 1 (Whole-file LZ4) vs Option 2 (Fixed 1 MiB + LZ4) vs Option 3 (FastCDC + LZ4).
    #[test]
    fn compare_bplus_storage_reduction_options_on_synthetic_unity_data() {
        let tmp = tempfile::tempdir().unwrap();
        // Mix: 4 MiB incompressible PNG + 8 MiB compressible FBX + 16 MiB PSD (v1, v2 in-place 64 KiB edit, v3 shift-insert 137 B)
        let mut png = vec![0u8; 4 * 1024 * 1024];
        let mut s = 0x1122_3344_5566_7788u64;
        for c in png.chunks_mut(8) {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            c.copy_from_slice(&s.to_le_bytes());
        }
        let mut fbx = Vec::with_capacity(8 * 1024 * 1024);
        let mut idx = 0u64;
        while fbx.len() < 8 * 1024 * 1024 {
            let line = format!("FBX_NODE block={idx:06} v=[0.0,1.0,0.5] uv=[0.25,0.75]\n");
            let take = (8 * 1024 * 1024 - fbx.len()).min(line.len());
            fbx.extend_from_slice(&line.as_bytes()[..take]);
            idx += 1;
        }
        let mut psd_v1 = vec![0u8; 16 * 1024 * 1024];
        for (bidx, chunk) in psd_v1.chunks_mut(64 * 1024).enumerate() {
            if bidx % 2 == 0 {
                let p = format!("PSD_LAYER_{bidx:04}_RGBA_00112233");
                let pb = p.as_bytes();
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b = pb[i % pb.len()];
                }
            } else {
                for slot in chunk.chunks_mut(8) {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    slot.copy_from_slice(&s.to_le_bytes());
                }
            }
        }
        let mut psd_v2 = psd_v1.clone();
        let mid = psd_v2.len() / 2;
        for (i, b) in psd_v2[mid..mid + 64 * 1024].iter_mut().enumerate() {
            *b = (*b).wrapping_add((i & 0xFF) as u8).wrapping_add(1);
        }
        let mut psd_v3 = Vec::with_capacity(psd_v1.len() + 137);
        psd_v3.extend_from_slice(&psd_v1[..200 * 1024]);
        psd_v3.extend_from_slice(&[0x3Cu8; 137]);
        psd_v3.extend_from_slice(&psd_v1[200 * 1024..]);

        let files: Vec<(&str, &[u8])> = vec![
            ("png", &png),
            ("fbx", &fbx),
            ("psd_v1", &psd_v1),
            ("psd_v2_inplace", &psd_v2),
            ("psd_v3_shift", &psd_v3),
        ];

        // Option 0: Raw whole-file
        let opt0_bytes: usize = files.iter().map(|(_, d)| d.len()).sum();

        // Option 1: Whole-file LZ4 (with raw fallback)
        let t1 = Instant::now();
        let mut opt1_store: BTreeMap<String, usize> = BTreeMap::new();
        for (_, d) in &files {
            let h = sha256_hex(d);
            opt1_store
                .entry(h)
                .or_insert_with(|| encode_chunk_frame(d).len());
        }
        let opt1_bytes: usize = opt1_store.values().sum();
        let opt1_ms = t1.elapsed().as_millis();

        // Option 2: Fixed 1 MiB chunks + LZ4
        let t2 = Instant::now();
        let mut opt2_store: BTreeMap<String, usize> = BTreeMap::new();
        for (_, d) in &files {
            for c in d.chunks(1024 * 1024) {
                let h = sha256_hex(c);
                opt2_store
                    .entry(h)
                    .or_insert_with(|| encode_chunk_frame(c).len());
            }
        }
        let opt2_bytes: usize = opt2_store.values().sum();
        let opt2_ms = t2.elapsed().as_millis();

        // Option 3: FastCDC + LZ4
        let t3 = Instant::now();
        let mut opt3_store: BTreeMap<String, usize> = BTreeMap::new();
        for (name, d) in &files {
            let p = tmp.path().join(name);
            std::fs::write(&p, d).unwrap();
            chunk_file_stream(&p, |c| {
                let h = sha256_hex(c);
                opt3_store
                    .entry(h)
                    .or_insert_with(|| encode_chunk_frame(c).len());
                Ok(())
            })
            .unwrap();
        }
        let opt3_bytes: usize = opt3_store.values().sum();
        let opt3_ms = t3.elapsed().as_millis();

        println!(
            "STORAGE_OPT_COMPARE raw_whole={}B opt1_whole_lz4={}B({}ms) opt2_fixed1m_lz4={}B({}ms) opt3_fastcdc_lz4={}B({}ms)",
            opt0_bytes, opt1_bytes, opt1_ms, opt2_bytes, opt2_ms, opt3_bytes, opt3_ms
        );
        // FastCDC + LZ4 must beat raw, whole-file LZ4, AND fixed-1MiB LZ4 (thanks to shift-insert dedup)!
        assert!(opt3_bytes < opt2_bytes);
        assert!(opt2_bytes < opt1_bytes);
        assert!(opt1_bytes < opt0_bytes);
    }
}
