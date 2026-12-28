//! The 6-digit code that two PCs show when they meet for the first time.
//!
//! The code comes from both keys and from a random number of each PC. The PC that connects sends a
//! hash of its key and number first, and shows the number only after it got the other one. So
//! nobody between the two PCs can look for keys or numbers that give the same code on both
//! screens. One try has a chance of one in a million, and the listener allows one per second while
//! a question stays open for 90 seconds at most.

use crate::crypto::random_bytes_32;
use crate::transport::TransportError;
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;
use tokio::net::TcpStream;

/// The code of one pairing attempt. Another attempt between the same PCs has another code.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PairingCode(u32);

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03}-{:03}", self.0 / 1000, self.0 % 1000)
    }
}

/// What to do with a PC that has proven which key it owns.
pub enum Decision {
    Allow,
    /// With the reason.
    Refuse(&'static str),
    /// The user compares the codes and answers.
    Ask(flume::Receiver<bool>),
}

/// Gets the key of the other PC, and the code unless that PC runs a version from before 1.0.
/// Such a PC may only be let in when it is paired already.
pub type PairingPolicy = Arc<dyn Fn(&[u8; 32], Option<PairingCode>) -> Decision + Send + Sync>;

impl Decision {
    /// Waits for the user. Ends early when the other PC goes away.
    pub(crate) async fn settle(self, stream: &TcpStream) -> Result<(), TransportError> {
        let allowed = match self {
            Self::Allow => true,
            Self::Refuse(reason) => return Err(TransportError::Refused(reason.into())),
            Self::Ask(answer) => tokio::select! {
                answer = answer.recv_async() => answer.unwrap_or(false),
                () = hung_up(stream) => {
                    return Err(TransportError::Refused(
                        "the pairing was cancelled on the other PC".into(),
                    ));
                }
            },
        };
        if allowed {
            Ok(())
        } else {
            Err(TransportError::Refused(
                "the pairing was not approved".into(),
            ))
        }
    }
}

async fn hung_up(stream: &TcpStream) {
    // Data that is already here belongs to what comes after pairing, and hides a later end.
    if let Ok(1..) = stream.peek(&mut [0]).await {
        std::future::pending::<()>().await;
    }
}

/// The part of the handshake message that belongs to pairing. Versions before 1.0 send none.
pub(crate) fn part(payload: &[u8]) -> Option<[u8; 32]> {
    payload.try_into().ok()
}

fn commitment(key: &[u8; 32], number: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"yestkvm-pairing-commitment-v2");
    hasher.update(key);
    hasher.update(number);
    hasher.finalize().into()
}

fn code(keys: [&[u8; 32]; 2], numbers: [&[u8; 32]; 2]) -> PairingCode {
    let mut hasher = Sha256::new();
    hasher.update(b"yestkvm-pairing-code-v2");
    for bytes in keys.into_iter().chain(numbers) {
        hasher.update(bytes);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let raw = u64::from_be_bytes(digest[..8].try_into().expect("8 of 32 bytes"));
    PairingCode((raw % 1_000_000) as u32)
}

/// The PC that connects.
pub(crate) struct Caller {
    key: [u8; 32],
    /// Sent in the third message.
    pub number: [u8; 32],
}

impl Caller {
    pub fn new(key: [u8; 32]) -> Result<Self, TransportError> {
        Ok(Self {
            key,
            number: random_bytes_32()?,
        })
    }

    /// Sent in the first message.
    pub fn commitment(&self) -> [u8; 32] {
        commitment(&self.key, &self.number)
    }

    pub fn code(&self, their_key: &[u8; 32], their_number: &[u8; 32]) -> PairingCode {
        code([&self.key, their_key], [&self.number, their_number])
    }
}

/// The PC that is called.
pub(crate) struct Callee {
    commitment: [u8; 32],
    /// Sent in the second message.
    pub number: [u8; 32],
}

impl Callee {
    pub fn new(commitment: [u8; 32]) -> Result<Self, TransportError> {
        Ok(Self {
            commitment,
            number: random_bytes_32()?,
        })
    }

    pub fn code(
        &self,
        own_key: &[u8; 32],
        their_key: &[u8; 32],
        their_number: Option<[u8; 32]>,
    ) -> Result<PairingCode, TransportError> {
        let theirs = their_number
            .filter(|number| commitment(their_key, number) == self.commitment)
            .ok_or_else(|| {
                TransportError::Refused("the other PC changed its mind during pairing".into())
            })?;
        Ok(code([their_key, own_key], [&theirs, &self.number]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALLER: [u8; 32] = [1; 32];
    const CALLEE: [u8; 32] = [2; 32];

    #[test]
    fn both_pcs_get_the_same_code_and_each_attempt_another_one() {
        let attempt = || {
            let caller = Caller::new(CALLER).unwrap();
            let callee = Callee::new(caller.commitment()).unwrap();
            let shown = caller.code(&CALLEE, &callee.number);
            assert_eq!(
                callee.code(&CALLEE, &CALLER, Some(caller.number)).unwrap(),
                shown
            );
            assert_eq!(shown.to_string().len(), 7);
            shown.0
        };
        let codes: std::collections::HashSet<u32> = (0..50).map(|_| attempt()).collect();
        assert!(
            codes.len() > 45,
            "the code must not depend on the keys alone"
        );
    }

    #[test]
    fn a_number_or_key_picked_after_seeing_the_other_number_is_refused() {
        let caller = Caller::new(CALLER).unwrap();
        let callee = Callee::new(caller.commitment()).unwrap();
        assert!(callee.code(&CALLEE, &CALLER, Some([7; 32])).is_err());
        assert!(callee.code(&CALLEE, &[9; 32], Some(caller.number)).is_err());
        assert!(callee.code(&CALLEE, &CALLER, None).is_err());
    }

    #[test]
    fn someone_in_between_shows_different_codes() {
        // Two separate handshakes, with the key in the middle on one end of each.
        let middle = [3; 32];
        let same = (0..200)
            .filter(|_| {
                let first = Caller::new(CALLER).unwrap();
                let to_first = Callee::new(first.commitment()).unwrap();
                let second = Caller::new(middle).unwrap();
                let to_second = Callee::new(second.commitment()).unwrap();
                first.code(&middle, &to_first.number) == second.code(&CALLEE, &to_second.number)
            })
            .count();
        assert!(same < 3);
    }

    #[test]
    fn only_a_whole_number_counts_as_one() {
        assert_eq!(part(&[]), None);
        assert_eq!(part(&[0; 31]), None);
        assert_eq!(part(&[5; 32]), Some([5; 32]));
    }
}
