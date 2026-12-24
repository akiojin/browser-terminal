use browser_terminal::supervisor::holder::Status;
use serde_json::{json, Value};

pub fn target(id: &str, status: &Status) -> Value {
    let seat = json!({
        "area": vec![1u8; 16], "boot": vec![2u8; 16],
        "holder": status.holder, "id": id,
        "birth": uuid::Uuid::parse_str(&status.birth).unwrap().into_bytes(),
        "assignment": null, "launch_revision": null, "lock_revision": null, "history_start": 0
    });
    json!({"expected":seat, "record":{
        "version":1,"seat":seat,"history_end":0,"raw":0,"out":0,"last_id":0,
        "tail_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    }})
}
