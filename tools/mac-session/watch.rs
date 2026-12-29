//! Says whether a computer shows a picture, and records its video over one connection until the
//! standard input ends. `session.py` runs it, as an example of the viewer's client.
//!
//! Usage: `watch <address> <output.h265>`
//!
//! It prints `picture`, or `no picture: <reason>`, at first and with each change.

mod common;

use std::io::{Read as _, Write as _};

use color_eyre::eyre::{self, OptionExt as _};
use jetkvm_desktop_client::session::{Cipher, Destination, Session, SessionOptions, VideoCodecs};

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let usage = "usage: watch <address> <output>";
    let mut arguments = std::env::args().skip(1);
    let address = arguments.next().ok_or_eyre(usage)?.parse()?;
    let mut output = std::fs::File::create(arguments.next().ok_or_eyre(usage)?)?;

    let (video, pictures) = std::sync::mpsc::sync_channel(8);
    let mut options = SessionOptions {
        cipher: Cipher::default(),
        destination: Destination::any(address),
        acquaintance: common::acquaintance()?,
        codecs: VideoCodecs {
            h265: true,
            h264: false,
        },
        video_from_computer: true,
        login: None,
        statistics: false,
        tap: None,
    };
    let (session, _events) = Session::connect(&mut options, video, None).await?;
    std::thread::spawn(move || {
        pictures
            .iter()
            .try_for_each(|picture| output.write_all(&picture.data))
    });
    let (sender, mut ended) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        let _ = sender.send(());
    });

    let mut states = session.device_state();
    let mut told = String::new();
    loop {
        let video = states.borrow_and_update().video.clone();
        let now = match video.error {
            _ if video.ready => "picture".to_owned(),
            Some(reason) => format!("no picture: {reason}"),
            None => told.clone(),
        };
        if now != told {
            println!("{now}");
            told = now;
        }
        tokio::select! {
            () = session.closed() => eyre::bail!("the session ended"),
            _ = &mut ended => break,
            changed = states.changed() => changed?,
        }
    }
    session.close();
    session.closed().await;
    Ok(())
}
