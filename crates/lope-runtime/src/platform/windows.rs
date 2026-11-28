//! Windows process-tree inspection helper (parallel to linux.rs / macos.rs).

pub fn leader_state(pid: i32) -> String {
    lope_state::process::state(pid as i64)
}
