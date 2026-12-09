//! Viewer tokens: short-lived capabilities to watch, or drive, one Seat.
//!
//! A token is `base64url(payload) "." base64url(HMAC-SHA256(payload))`,
//! unpadded, where the payload is the JSON of [`ViewerClaims`]. The key is
//! the host's own, made at startup, so tokens die with the host. Both parts
//! use only `A-Z a-z 0-9 - _` and the dot, so a token fits a
//! `Sec-WebSocket-Protocol` value as is.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use hotseat_proto::SeatId;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{HostError, Result};

/// How long a token lasts when the request doesn't say: 15 minutes.
pub const DEFAULT_TTL_SECONDS: u64 = 900;
/// The longest a token may last: one day.
pub const MAX_TTL_SECONDS: u64 = 86_400;
/// The longest token [`TokenSigner::verify`] reads; anything longer is
/// refused before it is decoded.
const MAX_TOKEN_LEN: usize = 512;
/// Random bytes in a token's id.
const JTI_LEN: usize = 16;
/// Bytes in the signing key.
const KEY_LEN: usize = 32;
/// SHA-256's block size.
const HMAC_BLOCK_LEN: usize = 64;

/// What a viewer token allows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewerScope {
    /// Watch only: the host drops the viewer's input, resizes, clipboard
    /// and mode requests.
    #[default]
    Observe,
    /// Watch, and take over: input reaches the Seat while a person drives.
    Human,
}

/// What a valid token says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ViewerClaims {
    /// The one Seat it is for.
    pub seat_id: SeatId,
    /// What it allows.
    pub mode: ViewerScope,
    /// When it expires, in seconds since the Unix epoch.
    pub exp: u64,
    /// Its own random id, which names the viewer as an actor.
    pub jti: String,
}

/// Why a token was refused. Deliberately vague on the wire: every reason
/// answers `401`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// Not two base64url parts, or its payload is not claims.
    #[error("the viewer token is malformed")]
    Malformed,
    /// The signature doesn't match: forged or tampered with.
    #[error("the viewer token's signature is invalid")]
    BadSignature,
    /// Signed for another Seat.
    #[error("the viewer token is for another seat")]
    WrongSeat,
    /// Past its expiry.
    #[error("the viewer token has expired")]
    Expired,
}

/// A minted token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedToken {
    /// The token, as viewers send it.
    pub token: String,
    /// When it expires, in seconds since the Unix epoch.
    pub expires_at: u64,
}

/// Signs and verifies viewer tokens with one secret key.
pub struct TokenSigner {
    key: [u8; KEY_LEN],
}

impl std::fmt::Debug for TokenSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSigner").finish_non_exhaustive()
    }
}

impl TokenSigner {
    /// A signer with a fresh key from the operating system's CSPRNG.
    ///
    /// # Errors
    ///
    /// [`HostError::Random`] when the system has no randomness to give.
    pub fn generate() -> Result<Self> {
        let mut key = [0; KEY_LEN];
        getrandom::fill(&mut key).map_err(|error| HostError::Random(error.to_string()))?;
        Ok(Self { key })
    }

    /// A signer with a known key, for tests.
    #[must_use]
    pub const fn from_key(key: [u8; KEY_LEN]) -> Self {
        Self { key }
    }

    /// Mints a token for `seat` that lasts `ttl_seconds` from `now`.
    ///
    /// # Errors
    ///
    /// [`HostError::InvalidRequest`] for a lifetime outside
    /// `1..=`[`MAX_TTL_SECONDS`], and [`HostError::Random`] when there is no
    /// randomness for the token's id.
    pub fn sign(
        &self,
        seat: &SeatId,
        mode: ViewerScope,
        ttl_seconds: u64,
        now: u64,
    ) -> Result<SignedToken> {
        if !(1..=MAX_TTL_SECONDS).contains(&ttl_seconds) {
            return Err(HostError::InvalidRequest(format!(
                "ttlSeconds must be between 1 and {MAX_TTL_SECONDS}"
            )));
        }
        let mut jti = [0; JTI_LEN];
        getrandom::fill(&mut jti).map_err(|error| HostError::Random(error.to_string()))?;
        let claims = ViewerClaims {
            seat_id: seat.clone(),
            mode,
            exp: now.saturating_add(ttl_seconds),
            jti: hex(&jti),
        };
        let payload = serde_json::to_vec(&claims)
            .map_err(|error| HostError::InvalidRequest(error.to_string()))?;
        let payload = URL_SAFE_NO_PAD.encode(payload);
        let signature =
            URL_SAFE_NO_PAD.encode(self.mac(payload.as_bytes()).finalize().into_bytes());
        Ok(SignedToken {
            token: format!("{payload}.{signature}"),
            expires_at: claims.exp,
        })
    }

    /// Checks `token`'s signature, in constant time, then that it is for
    /// `seat` and not expired at `now`.
    ///
    /// # Errors
    ///
    /// The [`TokenError`] that refused it.
    pub fn verify(&self, token: &str, seat: &SeatId, now: u64) -> Result<ViewerClaims, TokenError> {
        if token.len() > MAX_TOKEN_LEN {
            return Err(TokenError::Malformed);
        }
        let (payload, signature) = token.split_once('.').ok_or(TokenError::Malformed)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| TokenError::Malformed)?;
        self.mac(payload.as_bytes())
            .verify_slice(&signature)
            .map_err(|_| TokenError::BadSignature)?;
        let payload = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| TokenError::Malformed)?;
        let claims: ViewerClaims =
            serde_json::from_slice(&payload).map_err(|_| TokenError::Malformed)?;
        if claims.seat_id != *seat {
            return Err(TokenError::WrongSeat);
        }
        if now >= claims.exp {
            return Err(TokenError::Expired);
        }
        Ok(claims)
    }

    fn mac(&self, payload: &[u8]) -> Hmac<Sha256> {
        // HMAC pads a key shorter than the hash's block with zeros, so the
        // padded block is the same key, and takes no fallible length check.
        let mut block = [0; HMAC_BLOCK_LEN];
        block[..KEY_LEN].copy_from_slice(&self.key);
        let mut mac = <Hmac<Sha256> as KeyInit>::new(&block.into());
        mac.update(payload);
        mac
    }
}

/// Seconds since the Unix epoch.
#[must_use]
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn seat(id: &str) -> SeatId {
        id.parse().expect("valid id")
    }

    fn signer() -> TokenSigner {
        TokenSigner::from_key([7; KEY_LEN])
    }

    #[test]
    fn a_token_round_trips_for_both_scopes() {
        for mode in [ViewerScope::Observe, ViewerScope::Human] {
            let signed = signer()
                .sign(&seat("seat_a"), mode, 60, NOW)
                .expect("signs");
            assert_eq!(signed.expires_at, NOW + 60);
            let claims = signer()
                .verify(&signed.token, &seat("seat_a"), NOW + 59)
                .expect("verifies");
            assert_eq!(claims.mode, mode);
            assert_eq!(claims.seat_id, seat("seat_a"));
            assert_eq!(claims.jti.len(), JTI_LEN * 2);
            assert!(
                signed
                    .token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
                "{}",
                signed.token
            );
        }
    }

    #[test]
    fn tampering_with_either_part_is_refused() {
        let signed = signer()
            .sign(&seat("seat_a"), ViewerScope::Observe, 60, NOW)
            .expect("signs");
        let (payload, signature) = signed.token.split_once('.').expect("two parts");

        let mut forged = signature.as_bytes().to_vec();
        forged[0] = if forged[0] == b'A' { b'B' } else { b'A' };
        let forged = format!("{payload}.{}", String::from_utf8(forged).expect("ascii"));
        assert_eq!(
            signer().verify(&forged, &seat("seat_a"), NOW),
            Err(TokenError::BadSignature)
        );

        // Escalating the scope in the payload breaks the signature.
        let claims = ViewerClaims {
            seat_id: seat("seat_a"),
            mode: ViewerScope::Human,
            exp: NOW + 60,
            jti: "00".repeat(JTI_LEN),
        };
        let escalated = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("json"));
        assert_eq!(
            signer().verify(&format!("{escalated}.{signature}"), &seat("seat_a"), NOW),
            Err(TokenError::BadSignature)
        );

        // Another host's key signs nothing this one accepts.
        assert_eq!(
            TokenSigner::from_key([8; KEY_LEN]).verify(&signed.token, &seat("seat_a"), NOW),
            Err(TokenError::BadSignature)
        );
    }

    #[test]
    fn a_token_is_for_one_seat_until_it_expires() {
        let signed = signer()
            .sign(&seat("seat_a"), ViewerScope::Human, 60, NOW)
            .expect("signs");
        assert_eq!(
            signer().verify(&signed.token, &seat("seat_b"), NOW),
            Err(TokenError::WrongSeat)
        );
        assert_eq!(
            signer().verify(&signed.token, &seat("seat_a"), NOW + 60),
            Err(TokenError::Expired)
        );
    }

    #[test]
    fn malformed_tokens_are_refused() {
        let long = "a".repeat(MAX_TOKEN_LEN + 1);
        for token in ["", ".", "abc", "abc.", "!!.!!", "e30.AAAA", &long] {
            assert!(
                signer().verify(token, &seat("seat_a"), NOW).is_err(),
                "{token:?}"
            );
        }
    }

    #[test]
    fn lifetimes_are_bounded() {
        for ttl in [0, MAX_TTL_SECONDS + 1] {
            assert!(matches!(
                signer().sign(&seat("seat_a"), ViewerScope::Observe, ttl, NOW),
                Err(HostError::InvalidRequest(_))
            ));
        }
        assert!(
            signer()
                .sign(&seat("seat_a"), ViewerScope::Observe, MAX_TTL_SECONDS, NOW)
                .is_ok()
        );
    }
}
