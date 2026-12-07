//! Pairing code formats: one-time codes, agent approval codes, device verification codes and
//! the rotating desktop bootstrap token.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use t3rs_contracts::AuthMcpClientAccess;

use crate::encoding::{hex, random_bytes, timing_safe_eq};
use crate::time::{EpochMillis, HOUR_MS};

/// No 0/O or 1/I, so a code survives being read aloud or typed by hand.
pub const PAIRING_CODE_ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const PAIRING_CODE_LENGTH: usize = 12;

/// Subjects reserved for one kind and level of MCP authorization.
pub const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
/// Peer-link subjects stay under the approval prefix so older servers refuse them too.
pub const PEER_LINK_PAIRING_SUBJECT_PREFIX: &str = "mcp-approval:peer-link:";

/// Accept previous/current windows for token lifetime and the next window for clock lag.
pub const DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS: i64 = 12 * HOUR_MS;

/// Draws a code uniformly: bytes past the largest multiple of the alphabet size are rejected
/// instead of folded, so no character is more likely than another.
pub fn generate_pairing_token_with(mut random: impl FnMut(usize) -> Vec<u8>) -> String {
    let alphabet = PAIRING_CODE_ALPHABET.as_bytes();
    let limit = (256 / alphabet.len()) * alphabet.len();
    let mut credential = String::with_capacity(PAIRING_CODE_LENGTH);
    while credential.len() < PAIRING_CODE_LENGTH {
        for byte in random(PAIRING_CODE_LENGTH) {
            if usize::from(byte) >= limit {
                continue;
            }
            credential.push(alphabet[usize::from(byte) % alphabet.len()] as char);
            if credential.len() == PAIRING_CODE_LENGTH {
                break;
            }
        }
    }
    credential
}

pub fn generate_pairing_token() -> String {
    generate_pairing_token_with(random_bytes)
}

fn is_pairing_token(value: &str) -> bool {
    value.len() == PAIRING_CODE_LENGTH
        && value
            .chars()
            .all(|character| PAIRING_CODE_ALPHABET.contains(character.to_ascii_uppercase()))
}

const MCP_APPROVAL_LEVELS: [(AuthMcpClientAccess, &str); 5] = [
    (AuthMcpClientAccess::ReadOnly, "READ"),
    (AuthMcpClientAccess::ApprovalRequired, "SUPERVISED"),
    (AuthMcpClientAccess::AutoAcceptEdits, "EDITS"),
    (AuthMcpClientAccess::Auto, "AUTO"),
    (AuthMcpClientAccess::FullAccess, "FULL"),
];

/// A pairing code that approves one agent sign-in at `access`, such as `AUTO-Q8RZ3NWD5KTC`.
/// `None` for an access level this build does not know.
pub fn mcp_approval_code(access: &AuthMcpClientAccess, token: &str) -> Option<String> {
    MCP_APPROVAL_LEVELS
        .iter()
        .find(|(level, _)| level == access)
        .map(|(_, prefix)| format!("{prefix}-{token}"))
}

/// The level a code approves and the code as issued, or `None` for any other code.
pub fn parse_mcp_approval_code(code: &str) -> Option<(AuthMcpClientAccess, String)> {
    let (prefix, token) = code.trim().split_once('-')?;
    if !is_pairing_token(token) {
        return None;
    }
    let (access, prefix) = MCP_APPROVAL_LEVELS
        .iter()
        .find(|(_, known)| known.eq_ignore_ascii_case(prefix))?;
    Some((
        access.clone(),
        format!("{prefix}-{}", token.to_ascii_uppercase()),
    ))
}

/// The form a presented credential is stored under. Only credentials in the issued pairing-code
/// formats are case-insensitive; people type codes in groups such as XXXX-XXXX-XXXX.
pub fn normalize_presented_credential(credential: &str) -> String {
    let compact: String = credential
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if is_pairing_token(&compact) {
        return compact.to_ascii_uppercase();
    }
    parse_mcp_approval_code(credential).map_or_else(|| credential.to_owned(), |(_, code)| code)
}

const BASE64URL_ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// A short code both sides show for a T3 Connect device, read from its proof key thumbprint.
/// The waiting device and the approver compare it so an approval lands on the device in hand.
pub fn connect_device_verification_code(proof_key_thumbprint: &str) -> String {
    let alphabet = PAIRING_CODE_ALPHABET.as_bytes();
    let code: String = proof_key_thumbprint
        .chars()
        .take(8)
        .map(|character| {
            let value = BASE64URL_ALPHABET.find(character).unwrap_or(0);
            alphabet[value % alphabet.len()] as char
        })
        .collect();
    let split = code.len().min(4);
    format!("{}-{}", &code[..split], &code[split..])
}

fn derive_desktop_token(secret: &str, window: i64) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(format!("t3-desktop-bootstrap:{window}").as_bytes());
    hex(&mac.finalize().into_bytes())
}

pub fn current_desktop_bootstrap_token(secret: &str, now: EpochMillis) -> String {
    derive_desktop_token(secret, now.div_euclid(DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS))
}

pub fn is_valid_desktop_bootstrap_token(secret: &str, token: &str, now: EpochMillis) -> bool {
    let current = now.div_euclid(DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS);
    // Check every window so timing does not reveal which one matched.
    [current - 1, current, current + 1]
        .into_iter()
        .map(|window| {
            timing_safe_eq(
                derive_desktop_token(secret, window).as_bytes(),
                token.as_bytes(),
            )
        })
        .fold(false, |matched, this| matched | this)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_use_the_alphabet_and_reject_biased_bytes() {
        let token = generate_pairing_token();
        assert_eq!(token.len(), PAIRING_CODE_LENGTH);
        assert!(token.chars().all(|c| PAIRING_CODE_ALPHABET.contains(c)));
        // 32 divides 256, so every byte is usable and maps by modulo.
        let fixed = generate_pairing_token_with(|n| (0..n as u8).map(|i| i + 30).collect());
        assert_eq!(fixed, "YZ23456789AB");
    }

    #[test]
    fn approval_codes_round_trip_case_insensitively() {
        let code = mcp_approval_code(&AuthMcpClientAccess::Auto, "Q8RZ3NWD5KTC").unwrap();
        assert_eq!(code, "AUTO-Q8RZ3NWD5KTC");
        assert_eq!(
            parse_mcp_approval_code(" auto-q8rz3nwd5ktc "),
            Some((AuthMcpClientAccess::Auto, code.clone()))
        );
        assert_eq!(parse_mcp_approval_code("ROOT-Q8RZ3NWD5KTC"), None);
        assert_eq!(parse_mcp_approval_code("AUTO-Q8RZ3NWD5KT"), None);
        assert_eq!(parse_mcp_approval_code("AUTO-Q8RZ3NWD5KT0"), None);
        assert_eq!(
            mcp_approval_code(&AuthMcpClientAccess::Unknown("x".into()), "T"),
            None
        );
    }

    #[test]
    fn presented_credentials_normalize_only_in_code_formats() {
        assert_eq!(
            normalize_presented_credential("q8rz-3nwd 5ktc"),
            "Q8RZ3NWD5KTC"
        );
        assert_eq!(
            normalize_presented_credential("edits-q8rz3nwd5ktc"),
            "EDITS-Q8RZ3NWD5KTC"
        );
        // Anything else, such as a desktop seed, is matched exactly.
        assert_eq!(
            normalize_presented_credential("Some-Opaque_token"),
            "Some-Opaque_token"
        );
    }

    #[test]
    fn verification_codes_are_stable() {
        assert_eq!(
            connect_device_verification_code("ABCDEFGHrest"),
            "2345-6789"
        );
        assert_eq!(connect_device_verification_code("gh-_!"), "23YZ-2");
    }

    #[test]
    fn desktop_tokens_span_three_windows() {
        let now = 1_700_000_000_000;
        let token = current_desktop_bootstrap_token("secret", now);
        assert_eq!(token.len(), 64);
        for offset in [-1, 0, 1] {
            assert!(is_valid_desktop_bootstrap_token(
                "secret",
                &token,
                now + offset * DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS
            ));
        }
        assert!(!is_valid_desktop_bootstrap_token(
            "secret",
            &token,
            now + 2 * DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS
        ));
        assert!(!is_valid_desktop_bootstrap_token("other", &token, now));
    }
}
