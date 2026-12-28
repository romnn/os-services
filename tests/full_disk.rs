//! What the program does when it cannot write what it says, as to a log on a full
//! disk.
#![cfg(target_os = "linux")]

use std::{fs::File, process::Command};

/// A panic would end the command with 101.
#[test]
fn a_message_that_cannot_be_written_is_lost_and_nothing_else() {
    let full = File::options().write(true).open("/dev/full").unwrap();
    // The command has to say that this KVM is not approved, or that it cannot look.
    let status = Command::new(env!("CARGO_BIN_EXE_ipkvm-os-services"))
        .args(["--forget-kvm", &"0".repeat(64)])
        .envs([("HOME", "/dev/null"), ("XDG_CONFIG_HOME", "/dev/null")])
        .stderr(full)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}
