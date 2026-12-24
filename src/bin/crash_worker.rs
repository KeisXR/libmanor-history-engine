use libmanor_history::{CaptureReason, OpenOptions, Store};
use std::env;
use std::path::PathBuf;

fn main() {
    let mut args = env::args().skip(1);
    let action = args.next().expect("action");
    let store = PathBuf::from(args.next().expect("store"));
    match action.as_str() {
        "capture" | "working_backup" => {
            let input = PathBuf::from(args.next().expect("input"));
            let mut store = Store::open(store, OpenOptions::default()).expect("open");
            let reason = if action == "working_backup" {
                CaptureReason::WorkingBackup
            } else {
                CaptureReason::Manual
            };
            store.capture(&input, reason).expect("capture");
        }
        "recover" => {
            let mut store = Store::open(store, OpenOptions::default()).expect("open");
            store.recover().expect("recover");
        }
        "rebuild" => {
            let mut store = Store::open(store, OpenOptions::default()).expect("open");
            store.rebuild_index().expect("rebuild");
        }
        "retire" => {
            let op = args.next().expect("op");
            let mut store = Store::open(store, OpenOptions::default()).expect("open");
            store.retire_incomplete(&op).expect("retire");
        }
        "export" => {
            let point_id = args.next().expect("point_id");
            let dest = PathBuf::from(args.next().expect("dest"));
            let mut store = Store::open(store, OpenOptions::default()).expect("open");
            let plan = store.plan_export(&point_id, &dest).expect("plan_export");
            store.export(&plan).expect("export");
        }
        other => panic!("unknown action {other}"),
    }
}
