//! A commissionable bridge with no traffic must sleep. Before StableWaker the
//! rs-matter timer queue spun on Tokio's current-thread runtime at over 150% of
//! a core; this keeps that regression from coming back unnoticed. It is the
//! only test in this binary so the process CPU time is the bridge's own.
#![cfg(not(target_os = "espidf"))]
#![recursion_limit = "256"]
use matter_contacts::{Commissioning, Detector, Readings, serve_sensors};
use std::time::{Duration, Instant};

fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    // Fields after the parenthesised command name; utime and stime are 14 and 15.
    let rest = &stat[stat.rfind(')').unwrap() + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

#[test]
fn idle_bridge_uses_under_two_percent_of_a_core() {
    let dir = std::env::temp_dir().join(format!("matter-contacts-idle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (_tx, rx) =
        tokio::sync::watch::channel(Readings::from([(1, (Detector::Contact, Some(true)))]));
    let port = 20000 + (std::process::id() % 20000) as u16;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let measured = runtime.block_on(async {
        let c = Commissioning {
            instance: "0123456789abcdef01234567",
            passcode: 20202021,
            discriminator: 3840,
            port,
        };
        let measure = async {
            // Let startup (key generation, storage, first advertisements) finish.
            tokio::time::sleep(Duration::from_secs(3)).await;
            let (t0, c0) = (Instant::now(), cpu_ticks());
            tokio::time::sleep(Duration::from_secs(10)).await;
            (t0.elapsed(), cpu_ticks() - c0)
        };
        tokio::select! {
            r = serve_sensors(&dir, c, rx) => panic!("bridge stopped: {r:?}"),
            m = measure => m,
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let (wall, ticks) = measured;
    // USER_HZ is 100 on Linux.
    let share = ticks as f64 / 100.0 / wall.as_secs_f64();
    eprintln!(
        "idle CPU {:.2}% of a core over {:.1} s",
        share * 100.0,
        wall.as_secs_f64()
    );
    assert!(
        share < 0.02,
        "idle bridge used {:.1}% of a core",
        share * 100.0
    );
}
