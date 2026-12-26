//! Tells the user at the computer that there is no H.264 encoder. That is so
//! only under NVIDIA's X server, when NVENC does not open: elsewhere the CPU
//! encodes. The probes find it every 2 s, so the dialog opens once per start.
//! While video is off, the KVM shows the computer's HDMI output, so the dialog
//! also reaches a user at the KVM.

use crate::{approval::Dialog, usb_access::zenity};
use std::{
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

const TITLE: &str = "No video encoder";
const TEXT: &str = "IP-KVM OS Services has no video: the encoder of the NVIDIA graphics card \
                    would not open. The log of the service has the reason. Restart the computer \
                    if the NVIDIA driver was updated.";

/// Shows the dialog, the first time only, and writes the text to the log.
pub fn tell_once() {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!("ipkvm-os-services: {TEXT}");
    thread::spawn(move || {
        let mut notify = Command::new("notify-send");
        notify.args(["--urgency", "critical", TITLE, TEXT]);
        let mut dialog = Dialog::spawn(vec![zenity("--warning", TITLE, TEXT, &[]), notify]);
        // The dialog stays until the user closes it.
        while dialog.is_open() {
            let _ = dialog.approved();
            thread::sleep(Duration::from_millis(250));
        }
    });
}
