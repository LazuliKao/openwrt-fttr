//! V152-derived private PLOAM frame codecs for K155 FMCI mutual authentication.
//!
//! Layouts refer to the V152 OLT software-frame boundary, not a complete
//! optical wire frame.

/// V152 OLT F1 announcement: version 1, algorithm mask 3, selectors 0..=9.
pub fn fmci_ability(onu: u8) -> [u8; 12] {
    [onu, 0xf1, 1, 0, 0, 0, 3, 0, 9, 0, 0, 0]
}

/// Fields actually consumed by the V152 OLT from the peer's F1 response.
/// The peer response layout is not the same as the OLT announcement.
#[derive(Debug, PartialEq, Eq)]
pub struct PeerAbility {
    pub algorithm_mask: u16,
    pub min_selector: u8,
    pub max_selector: u8,
}

pub fn peer_ability(frame: &[u8; 12], onu: u8) -> Option<PeerAbility> {
    if frame[0] != onu || frame[1] != 0xf1 || frame[11] > frame[10] {
        return None;
    }
    Some(PeerAbility {
        algorithm_mask: u16::from_le_bytes([frame[8], frame[9]]),
        min_selector: frame[11],
        max_selector: frame[10],
    })
}

/// Plaintext of the V152 OLT F2 challenge, before authenticated encryption.
pub fn fmci_challenge_plaintext(challenge: [u8; 8]) -> [u8; 16] {
    let mut plaintext = [0; 16];
    plaintext[..8].copy_from_slice(&challenge);
    plaintext[8] = 0x80;
    plaintext
}

/// OLT F4 plaintext for the standard FTTR scene. The peer F2 plaintext must
/// already have passed GCM authentication; this function does not decrypt it.
pub fn fmci_f4_plaintext(peer_f2: &[u8; 16], serial_suffix: [u8; 4]) -> [u8; 16] {
    let mut plaintext = [0; 16];
    let challenge = u64::from_le_bytes(peer_f2[..8].try_into().unwrap());
    plaintext[..8].copy_from_slice(&challenge.wrapping_add(0x5678).to_le_bytes());
    plaintext[8..12].copy_from_slice(b"CcAa");
    plaintext[12..].copy_from_slice(&serial_suffix);
    plaintext
}

/// Validate the authenticated peer F4 for the standard FTTR scene.
/// Never call this on unverified ciphertext or an unauthenticated plaintext.
pub fn fmci_verify_peer_f4(peer_f4: &[u8; 16], challenge: [u8; 8], serial_suffix: [u8; 4]) -> bool {
    let expected = u64::from_le_bytes(challenge).wrapping_add(0x1234);
    &peer_f4[..4] == b"CcAa"
        && peer_f4[4..8] == serial_suffix
        && u64::from_le_bytes(peer_f4[8..].try_into().unwrap()) == expected
}

/// Split an already-constructed 48-byte authentication envelope into F2/F4.
pub fn auth_fragments(onu: u8, message: u8, envelope: &[u8; 48]) -> Option<[[u8; 12]; 6]> {
    if !matches!(message, 0xf2 | 0xf4) {
        return None;
    }
    let mut frames = [[0; 12]; 6];
    for (i, frame) in frames.iter_mut().enumerate() {
        let offset = i * 8;
        frame[..4].copy_from_slice(&[onu, message, 48, offset as u8]);
        frame[4..].copy_from_slice(&envelope[offset..offset + 8]);
    }
    Some(frames)
}

/// One-message assembler: callers must discard it on timeout or registration change.
pub struct AuthFragments {
    data: [u8; 48],
    seen: u8,
    message: Option<u8>,
    onu: Option<u8>,
}

impl Default for AuthFragments {
    fn default() -> Self {
        Self {
            data: [0; 48],
            seen: 0,
            message: None,
            onu: None,
        }
    }
}

impl AuthFragments {
    pub fn push(&mut self, frame: &[u8; 12]) -> Result<Option<[u8; 48]>, &'static str> {
        let offset = frame[3] as usize;
        if !matches!(frame[1], 0xf2 | 0xf4) || frame[2] != 48 || offset >= 48 || offset % 8 != 0 {
            return Err("invalid authentication fragment");
        }
        if self.onu.is_some_and(|id| id != frame[0])
            || self.message.is_some_and(|id| id != frame[1])
        {
            return Err("fragment belongs to another message");
        }
        let bit = 1 << (offset / 8);
        if self.seen & bit != 0 && self.data[offset..offset + 8] != frame[4..] {
            *self = Self::default();
            return Err("conflicting authentication fragment");
        }
        self.onu = Some(frame[0]);
        self.message = Some(frame[1]);
        self.data[offset..offset + 8].copy_from_slice(&frame[4..]);
        self.seen |= bit;
        if self.seen == 0x3f {
            let data = self.data;
            *self = Self::default();
            Ok(Some(data))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ability_directions_are_distinct() {
        assert_eq!(fmci_ability(3), [3, 0xf1, 1, 0, 0, 0, 3, 0, 9, 0, 0, 0]);
        let mut peer = [0; 12];
        peer[0] = 3;
        peer[1] = 0xf1;
        peer[8] = 3;
        peer[10] = 9;
        assert_eq!(
            peer_ability(&peer, 3),
            Some(PeerAbility {
                algorithm_mask: 3,
                min_selector: 0,
                max_selector: 9
            })
        );
        assert_eq!(peer_ability(&peer, 4), None);
        peer[11] = 10;
        assert_eq!(peer_ability(&peer, 3), None);
    }

    #[test]
    fn fmci_challenges_check_scene_identity_and_wrapping() {
        let challenge = (u64::MAX - 1).to_le_bytes();
        let f2 = fmci_challenge_plaintext(challenge);
        assert_eq!(f2[8], 0x80);
        assert_eq!(&f2[9..], &[0; 7]);
        let serial = [1, 2, 3, 4];
        let outgoing = fmci_f4_plaintext(&f2, serial);
        assert_eq!(
            u64::from_le_bytes(outgoing[..8].try_into().unwrap()),
            0x5676
        );
        assert_eq!(&outgoing[8..12], b"CcAa");
        assert_eq!(&outgoing[12..], &serial);
        let mut incoming = [0; 16];
        incoming[..4].copy_from_slice(b"CcAa");
        incoming[4..8].copy_from_slice(&serial);
        incoming[8..].copy_from_slice(&0x1232u64.to_le_bytes());
        assert!(fmci_verify_peer_f4(&incoming, challenge, serial));
        incoming[4] ^= 1;
        assert!(!fmci_verify_peer_f4(&incoming, challenge, serial));
        incoming[4] ^= 1;
        incoming[0] ^= 1;
        assert!(!fmci_verify_peer_f4(&incoming, challenge, serial));
        incoming[0] ^= 1;
        incoming[8] ^= 1;
        assert!(!fmci_verify_peer_f4(&incoming, challenge, serial));
    }

    #[test]
    fn authentication_fragments_require_consistency_and_full_coverage() {
        let mut payload = [0; 48];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = i as u8;
        }
        let frames = auth_fragments(3, 0xf2, &payload).unwrap();
        let mut assembler = AuthFragments::default();
        for i in [5, 2, 0, 4, 1] {
            assert_eq!(assembler.push(&frames[i]), Ok(None));
        }
        assert_eq!(assembler.push(&frames[3]), Ok(Some(payload)));
        assert_eq!(assembler.push(&frames[0]), Ok(None));
        let mut bad = frames[0];
        bad[4] ^= 1;
        assert!(assembler.push(&bad).is_err());
        assert_eq!(assembler.push(&frames[1]), Ok(None));
        assert!(auth_fragments(3, 0xf3, &payload).is_none());
    }
}
