//! The encryption of a packet, without anything else that str0m does for it.

use std::time::{Duration, Instant};

use str0m::crypto::{AeadAes128GcmCipher, CryptoProvider};

/// An RTP header with the extensions that the service sends.
const HEADER: usize = 28;
const TAG: usize = 16;

pub struct Cipher {
    cipher: Box<dyn AeadAes128GcmCipher>,
    /// The bytes of a picture in each packet.
    payload: usize,
    /// A keyframe, which no processor has whole in its nearest cache.
    data: Vec<u8>,
    output: Vec<u8>,
    sent: u64,
}

impl Cipher {
    pub fn new(provider: &CryptoProvider, payload: usize) -> Self {
        let factory = provider.srtp_provider.aead_aes_128_gcm();
        Self {
            cipher: factory.create_cipher([7; 16], true),
            payload,
            data: (0..crate::KEYFRAME).map(|byte| byte as u8).collect(),
            output: vec![0; payload + TAG],
            sent: 0,
        }
    }

    /// Encrypts the packets of a picture of this size.
    pub fn picture(&mut self, bytes: usize) -> Duration {
        let started = Instant::now();
        for payload in self.data[..bytes].chunks(self.payload) {
            self.sent += 1;
            let mut nonce = [0; 12];
            nonce[4..].copy_from_slice(&self.sent.to_be_bytes());
            let output = &mut self.output[..payload.len() + TAG];
            self.cipher
                .encrypt(&nonce, &[0x80; HEADER], payload, output)
                .expect("AES-128-GCM encrypts a packet");
        }
        started.elapsed()
    }
}
