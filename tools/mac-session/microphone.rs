//! Speaks into the microphone that a computer has for its viewers: a tone that says by its pitch which
//! second it is, by the clock of this computer.
//!
//! It is 1000 Hz in each second that ends with 0, 1200 Hz in one that ends with 1, and so on up to
//! 2800 Hz.
//!
//! `session.py` runs it, in place of the example of the viewer's client with this name.
//!
//! Usage: `microphone <address>`
//!
//! The standard input says `on` or `off`, or `vanish` to end the program without a word to the computer.
//! It prints `ready`, then `on` with the time from which it speaks and `off` with the one up to which it
//! spoke, also before it vanishes, both in seconds since 1970, or `refused` with the reason.
//! It prints `late` with the milliseconds when this computer came to a part of the tone too late, as the
//! client can leave such a part out, and `ended` with the reason when the computer ends it.

mod common;

use std::f32::consts::TAU;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{self, OptionExt as _};
use jetkvm_desktop_client::microphone::{self, Offer, Voice, VoicePacket};
use jetkvm_desktop_client::session::{
    Audio, Cipher, Destination, Session, SessionOptions, VideoCodecs,
};
use tokio::task::JoinHandle;

/// Well below the age at which the client leaves a packet out.
const LATE: Duration = Duration::from_millis(50);

#[tokio::main]
async fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    let address = std::env::args().nth(1);
    let address = address.ok_or_eyre("usage: microphone <address>")?.parse()?;

    let (video, _) = std::sync::mpsc::sync_channel(1);
    let mut options = SessionOptions {
        cipher: Cipher::default(),
        destination: Destination::any(address),
        acquaintance: common::acquaintance()?,
        codecs: VideoCodecs {
            h265: true,
            h264: true,
        },
        video_from_computer: false,
        login: None,
        statistics: false,
        tap: None,
    };
    let (session, _events) = Session::connect(&mut options, video, Some(Audio::Microphone)).await?;
    println!("ready");

    let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut speaking: Option<(Voice, JoinHandle<Duration>)> = None;
    loop {
        let line = tokio::select! {
            () = session.closed() => {
                if let Some((voice, tone)) = speaking.take() {
                    voice.end();
                    // It may still have to say that it was late.
                    tone.await?;
                }
                eyre::bail!("the session ended");
            }
            problem = lost(speaking.as_ref().map(|(voice, _)| voice)) => {
                println!("ended: {problem}");
                speaking = None;
                continue;
            }
            line = lines.recv() => line,
        };
        let mut until = Duration::ZERO;
        if let Some((voice, tone)) = speaking.take() {
            voice.end();
            until = tone.await?;
        }
        match line.as_deref() {
            None => break,
            Some("on") => match turn_on(&session).await {
                Ok((voice, start, since)) => {
                    println!("on {:.6}", since.as_secs_f64());
                    let tone = tokio::spawn(speak(voice.clone(), start, since));
                    speaking = Some((voice, tone));
                }
                Err(err) => println!("refused: {err:#}"),
            },
            Some("off") => {
                microphone::switch(&session, false).await?;
                println!("off {:.6}", until.as_secs_f64());
            }
            Some("vanish") => {
                println!("off {:.6}", until.as_secs_f64());
                std::process::exit(0);
            }
            Some(line) => eyre::bail!("no such line: {line}"),
        }
    }
    session.close();
    session.closed().await;
    Ok(())
}

/// Returns the voice and when the computer had turned its microphone on, also as the time since 1970.
async fn turn_on(session: &Session) -> eyre::Result<(Voice, Instant, Duration)> {
    let offer = microphone::offer(session).await?;
    eyre::ensure!(offer == Offer::Takes, "it has no microphone: {offer:?}");
    let voice = session.open_voice().ok_or_eyre("it takes no voice")?;
    microphone::switch(session, true).await?;
    let since = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok((voice, Instant::now(), since))
}

/// Waits until the computer ends the voice, and returns why.
async fn lost(voice: Option<&Voice>) -> String {
    if let Some(voice) = voice {
        voice.ended().await;
        if let Some(problem) = voice.problem() {
            return problem.into();
        }
    }
    std::future::pending().await
}

/// Sends each packet once its last sample would have been recorded, from `start` on, which is `since` 1970,
/// until the `voice` ends, and returns when that was.
async fn speak(voice: Voice, start: Instant, since: Duration) -> Duration {
    let codec = voice.codec();
    let samples = codec.samples(codec.packet_time());
    let mut elapsed = Duration::ZERO;
    while voice.is_open() {
        let samples = (0..samples)
            .map(|sample| {
                let time = since + elapsed + Duration::from_secs(sample) / codec.sample_rate();
                // Each pitch has whole waves in a second, so one goes over into the next.
                let into_second = Duration::from_nanos(time.subsec_nanos().into());
                let pitch = u16::try_from(1_000 + 200 * (time.as_secs() % 10)).unwrap_or(u16::MAX);
                0.5 * (f32::from(pitch) * TAU * into_second.as_secs_f32()).sin()
            })
            .collect();
        let recorded = start + elapsed;
        elapsed += codec.packet_time();
        tokio::time::sleep_until((start + elapsed).into()).await;
        let late = (start + elapsed).elapsed();
        if late > LATE {
            println!("late {}", late.as_millis());
        }
        voice.send(VoicePacket { samples, recorded });
    }
    since + elapsed
}
