use super::Action;
use objc2::rc::autoreleasepool;
use objc2_core_services::{
    kAEDefaultTimeout, kAENoReply, kAERestart, kAEShutDown, kAESleep, kAnyTransactionID,
    kAutoGenerateReturnID, kCoreEventClass, typeProcessSerialNumber, AESendMessage,
};
use objc2_foundation::NSAppleEventDescriptor as Descriptor;
use std::{io, ptr};

/// Apple’s QA1134 addresses loginwindow as the system process. It gives
/// applications a chance to cancel a restart or shutdown.
pub(super) fn request(action: Action) -> io::Result<()> {
    let id = match action {
        Action::Restart => kAERestart,
        Action::Sleep => kAESleep,
        Action::Shutdown => kAEShutDown,
    };
    autoreleasepool(|_| {
        // ProcessSerialNumber has two words, zero and kSystemProcess.
        let system = [0_u32, 1];
        // SAFETY: the descriptor copies both words before the call returns.
        let target = unsafe {
            Descriptor::descriptorWithDescriptorType_bytes_length(
                typeProcessSerialNumber,
                system.as_ptr().cast(),
                size_of_val(&system),
            )
        }
        .ok_or_else(|| io::Error::other("cannot address loginwindow"))?;
        let event =
            Descriptor::appleEventWithEventClass_eventID_targetDescriptor_returnID_transactionID(
                kCoreEventClass,
                id,
                Some(&target),
                kAutoGenerateReturnID as i16,
                kAnyTransactionID,
            );
        // SAFETY: the descriptor owns the event throughout the call. With
        // kAENoReply the system needs no storage for an answer.
        let status = unsafe {
            AESendMessage(
                event.aeDesc(),
                ptr::null_mut(),
                kAENoReply as i32,
                kAEDefaultTimeout.into(),
            )
        };
        match status {
            0 => Ok(()),
            _ => Err(io::Error::other(format!(
                "Apple event failed with status {status}"
            ))),
        }
    })
}
