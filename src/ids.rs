use crate::error::{ErrorCode, HistoryError, Result, Stage};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| {
        HistoryError::new(
            ErrorCode::Io,
            Stage::Open,
            format!("識別子を生成できません: {err}"),
            true,
            &["再試行"],
        )
    })?;
    Ok(hex::encode(bytes))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Returns true iff `s` is a canonical 64-character lowercase hexadecimal SHA-256 digest.
/// Always validate untrusted digests (e.g. from `meta_tree` or `sealed.json`) before slicing or joining paths.
pub fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn sha256_file(path: &std::path::Path) -> Result<(String, u64)> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|e| HistoryError::io(Stage::Verify, path, e))?;
    let mut hasher = Sha256::new();
    // Most Unity metadata files are under 4 KiB. Keep one fixed-size
    // buffer on the stack rather than allocating 512 KiB for every reopen.
    let mut buf = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| HistoryError::io(Stage::Verify, path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

pub fn lfs_pointer(sha256: &str, size: u64) -> Vec<u8> {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize {size}\n")
        .into_bytes()
}

/// Format current UTC wall-clock time as RFC 3339 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
/// Used strictly for human display metadata, never as an ID or ordering key.
pub fn utc_now_rfc3339() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days conversion (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[allow(dead_code)]
pub fn looks_like_lfs_pointer(bytes: &[u8]) -> bool {
    if bytes.len() > 1024 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.lines();
    if lines.next() != Some("version https://git-lfs.github.com/spec/v1") {
        return false;
    }
    let mut next = lines.next();
    while next.is_some_and(|line| line.starts_with("ext-")) {
        next = lines.next();
    }
    next.and_then(|l| l.strip_prefix("oid sha256:"))
        .is_some_and(is_valid_sha256)
        && lines
            .next()
            .and_then(|l| l.strip_prefix("size "))
            .is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) && n.parse::<u64>().is_ok()
            })
        && lines.next().is_none()
}

/// Compute Git's SHA-1 object ID for a blob (`"blob <len>\0" + bytes`).
pub fn git_blob_oid(bytes: &[u8]) -> String {
    let header = format!("blob {}\0", bytes.len());
    let mut sha1 = Sha1::new();
    sha1.update(header.as_bytes());
    sha1.update(bytes);
    hex::encode(sha1.finalize())
}

/// Compute Git's SHA-1 object ID for a tree from `(mode, oid_hex, name)` entries,
/// sorting with Git's canonical tree comparator (directories compare with a virtual trailing '/').
pub fn git_tree_oid(entries: &[(String, String, String)]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| {
        let a_dir = a.0 == "040000" || a.0 == "40000";
        let b_dir = b.0 == "040000" || b.0 == "40000";
        git_tree_name_cmp(a.2.as_bytes(), a_dir, b.2.as_bytes(), b_dir)
    });
    let mut body = Vec::new();
    for (mode, oid, name) in sorted {
        let raw_mode = if mode == "040000" {
            "40000"
        } else {
            mode.as_str()
        };
        body.extend_from_slice(raw_mode.as_bytes());
        body.push(b' ');
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        if let Ok(raw_oid) = hex::decode(&oid) {
            body.extend_from_slice(&raw_oid);
        }
    }
    let header = format!("tree {}\0", body.len());
    let mut sha1 = Sha1::new();
    sha1.update(header.as_bytes());
    sha1.update(&body);
    hex::encode(sha1.finalize())
}

fn git_tree_name_cmp(a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) -> std::cmp::Ordering {
    let min = a.len().min(b.len());
    for i in 0..min {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    let a_next = if a.len() > min {
        Some(a[min])
    } else if a_dir {
        Some(b'/')
    } else {
        None
    };
    let b_next = if b.len() > min {
        Some(b[min])
    } else if b_dir {
        Some(b'/')
    } else {
        None
    };
    a_next.cmp(&b_next)
}

/// Minimal RFC 3174 SHA-1 implementation for computing deterministic Git object IDs in-process.
struct Sha1 {
    h: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            h: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len * 8;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 20];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_blob_oid_matches_known_vectors() {
        assert_eq!(
            git_blob_oid(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            git_blob_oid(b"hello"),
            "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
        );
        assert_eq!(
            git_tree_oid(&[]),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
    }
}
