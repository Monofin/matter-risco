//! Read-only manufacturer characteristics shared with the optional HA diagnostics integration.
use risco_local::{SYSTEM_FLAGS, SystemStatus};
use serde_json::{Value, json};

pub const SUFFIX: &str = "-9921-4C72-BD75-74A5ED4F5EB3";
pub const SERVICE: u32 = 0x8ED30000;
pub const SYSTEM: u32 = SERVICE + 0x10;
pub const ARMED: u32 = SERVICE + 1;
pub const ALARMED: u32 = SERVICE + 2;

fn uuid(code: u32) -> String {
    format!("{code:08X}{SUFFIX}")
}

pub fn service(panel: bool) -> Value {
    let codes: Vec<u32> = if panel {
        (0..SYSTEM_FLAGS.len()).map(|n| SYSTEM + n as u32).collect()
    } else {
        vec![ARMED, ALARMED]
    };
    let chars: Vec<_> = codes
        .into_iter()
        .enumerate()
        .map(|(i, code)| {
            json!({
                "iid":31+i,"type":uuid(code),"format":"bool","perms":["pr","ev"],"value":null
            })
        })
        .collect();
    json!({"iid":30,"type":uuid(SERVICE),"characteristics":chars})
}

pub fn panel_values(status: Option<SystemStatus>) -> impl Iterator<Item = (u64, Option<bool>)> {
    (0..SYSTEM_FLAGS.len()).map(move |i| (31 + i as u64, status.map(|s| s.flag(i))))
}
