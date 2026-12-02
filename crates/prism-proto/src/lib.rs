pub mod audio;
pub mod control;
pub mod signal;
pub mod tile;
pub mod video;

pub use audio::*;
pub use control::*;
pub use signal::*;
pub use tile::*;
pub use video::*;

use sha2::{Digest, Sha256};

/// Hash a pairing password together with the peer ID and a domain separator
/// so plaintext passwords are never transmitted over the wire.
pub fn hash_password(peer_id: u64, password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"prismdesk-v1-auth:");
    hasher.update(peer_id.to_be_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    let result = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Format a numeric Peer ID as "123 456 789" for display.
pub fn format_peer_id(id: u64) -> String {
    let s = format!("{:09}", id % 1_000_000_000);
    format!("{} {} {}", &s[0..3], &s[3..6], &s[6..9])
}

/// Parse a user-entered Peer ID (ignoring spaces/dashes).
pub fn parse_peer_id(input: &str) -> Option<u64> {
    let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 12 {
        return None;
    }
    digits.parse::<u64>().ok()
}
