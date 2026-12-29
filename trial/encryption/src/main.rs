//! Compares the encryption that str0m can use for the pictures of a direct
//! connection, in the size and the number of packets that the service sends.
//!
//! Usage: `encryption-trial [seconds]`

mod cipher;
mod processor;
mod session;

use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};

use str0m::crypto::CryptoProvider;

use crate::{cipher::Cipher, session::Session};

/// An ordinary 4K picture at 29 Mbit/s and 60 pictures a second.
const PICTURE: usize = 60_000;
/// A keyframe of a full 4K desktop, about a thousand packets.
const KEYFRAME: usize = 1_100_000;
/// How many ordinary pictures one round has for each candidate.
const PICTURES: usize = 20;
/// The pictures after which the bandwidth of a session has settled.
const WARM_UP: usize = 300;

struct Candidate {
    name: &'static str,
    cipher: Cipher,
    session: Session,
    results: Vec<Series>,
}

/// One number of a candidate, measured many times.
struct Series {
    name: &'static str,
    all: Vec<f64>,
    /// The median of each round.
    rounds: Vec<f64>,
}

/// The candidates of this system. The first one is there twice, which shows how
/// much two runs of the same thing differ.
fn providers() -> Vec<(&'static str, CryptoProvider)> {
    vec![
        #[cfg(windows)]
        ("cng", str0m_wincrypto::default_provider()),
        #[cfg(windows)]
        ("cng again", str0m_wincrypto::default_provider()),
        #[cfg(not(all(windows, target_arch = "aarch64")))]
        ("openssl", str0m_openssl::default_provider()),
        #[cfg(unix)]
        ("openssl again", str0m_openssl::default_provider()),
        ("aws-lc", str0m_aws_lc_rs::default_provider()),
    ]
}

fn main() -> Result<(), Box<dyn Error>> {
    let seconds = std::env::args()
        .nth(1)
        .map_or(Ok(60), |text| text.parse())?;
    processor::describe();

    let mut candidates = Vec::new();
    for (name, provider) in providers() {
        let mut session = Session::connect(Arc::new(provider.clone()))?;
        for _ in 0..WARM_UP {
            session.picture(PICTURE)?;
        }
        candidates.push(Candidate {
            name,
            cipher: Cipher::new(&provider, session.payload()),
            session,
            results: Vec::new(),
        });
    }

    let end = Instant::now() + Duration::from_secs(seconds);
    let mut rounds = 0;
    while Instant::now() < end {
        // Another one comes first in each round.
        let first = rounds % candidates.len();
        candidates.rotate_left(first);
        for candidate in &mut candidates {
            candidate.round()?;
        }
        candidates.rotate_right(first);
        rounds += 1;
    }
    println!(
        "{rounds} rounds, {} bytes in a packet\n",
        candidates[0].session.payload()
    );
    report(&mut candidates);
    Ok(())
}

impl Candidate {
    fn round(&mut self) -> Result<(), Box<dyn Error>> {
        let mut samples = [const { Vec::new() }; 7];
        let [picture, keyframe, sent_picture, sent_keyframe, gap, slow_gap, processor] =
            &mut samples;
        for turn in 0..PICTURES {
            picture.push(micros(self.cipher.picture(PICTURE)));
            let mut sent = self.session.picture(PICTURE)?;
            sent_picture.push(micros(sent.took));
            sent.gaps.sort();
            gap.push(micros(sent.gaps[sent.gaps.len() / 2]));
            slow_gap.push(micros(sent.gaps[sent.gaps.len() * 9 / 10]));
            processor.push(micros(sent.processor) / (sent.bytes as f64 * 8.0 / 1e6));
            if turn % 10 == 0 {
                keyframe.push(micros(self.cipher.picture(KEYFRAME)));
                sent_keyframe.push(micros(self.session.picture(KEYFRAME)?.took));
            }
        }
        let names = [
            "encryption alone, picture, us",
            "encryption alone, keyframe, us",
            "encrypt and send, picture, us",
            "encrypt and send, keyframe, us",
            "from packet to packet, us",
            "from packet to packet, slowest tenth of a picture, us",
            "processor time for a megabit, us",
        ];
        if self.results.is_empty() {
            self.results = names.map(Series::new).into();
        }
        for (series, mut samples) in self.results.iter_mut().zip(samples) {
            series.rounds.push(quantile(&mut samples, 0.5));
            series.all.extend(samples);
        }
        Ok(())
    }
}

impl Series {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            all: Vec::new(),
            rounds: Vec::new(),
        }
    }
}

/// Prints a table for each number: its median, where its slowest tenth begins,
/// and how a round compares with the same round of the first candidate, in the
/// middle and at the ends of the middle 80 % of the rounds.
fn report(candidates: &mut [Candidate]) {
    for index in 0..candidates[0].results.len() {
        let first = candidates[0].name;
        let base = candidates[0].results[index].rounds.clone();
        println!("{}", candidates[0].results[index].name);
        for candidate in &mut *candidates {
            let series = &mut candidate.results[index];
            let mut ratios: Vec<_> = series
                .rounds
                .iter()
                .zip(&base)
                .map(|(a, b)| a / b)
                .collect();
            println!(
                "  {:<14} median {:>9.2}  slowest tenth {:>9.2}  against {first}: {:.3} ({:.3} to {:.3})",
                candidate.name,
                quantile(&mut series.all, 0.5),
                quantile(&mut series.all, 0.9),
                quantile(&mut ratios, 0.5),
                quantile(&mut ratios, 0.1),
                quantile(&mut ratios, 0.9),
            );
        }
    }
}

fn quantile(values: &mut [f64], share: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values[((values.len() - 1) as f64 * share).round() as usize]
}

fn micros(time: Duration) -> f64 {
    time.as_secs_f64() * 1e6
}
