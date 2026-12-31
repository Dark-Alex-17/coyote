//! Invite and reply codes: a session address and a one-time token written as Crockford
//! base32 with a two-symbol checksum, so a code read aloud or retyped by hand decodes to
//! exactly what was sent or is refused with a reason.

use crate::mesh::hex_lower;
use crate::mesh::invites::{InviteScope, InviteStore, Redeemed};
use crate::mesh::trust::{
    LiveMesh, MESH_OFF, TrustChange, TrustOptions, TrustOutcome, TrustStore, row_derives,
};

use anyhow::{Result, anyhow, bail};
use std::fmt;
use std::time::SystemTime;
use subtle::ConstantTimeEq;

pub(crate) const CODE_VERSION: u8 = 1;
pub(crate) const TOKEN_LEN: usize = 10;

const ADDRESS_LEN: usize = 16;
const PAYLOAD_LEN: usize = 1 + ADDRESS_LEN + TOKEN_LEN;
const PAYLOAD_BITS: usize = PAYLOAD_LEN * 8;
const DATA_SYMBOLS: usize = PAYLOAD_BITS.div_ceil(5);
const CODE_SYMBOLS: usize = DATA_SYMBOLS + 2;
const PREFIX: &str = "MESH";
const GROUP: usize = 4;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// x^5 + x^2 + 1, primitive, so `ALPHA` generates every nonzero element of GF(32).
const POLY: u8 = 0b10_0101;
const ALPHA: u8 = 2;
/// The data weights run ALPHA^0 to ALPHA^29 and repeat, leaving ALPHA^30 unused. A single
/// substituted symbol therefore never shifts the checksum by `REPLY_OFFSET`, whose ratio is
/// ALPHA^30, so a typo cannot turn one kind into the other.
const WEIGHT_CYCLE: usize = 30;
/// `[1, ALPHA^30]`.
const REPLY_OFFSET: [u8; 2] = [1, 0b1_0010];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodeKind {
    Invite,
    Reply,
}

impl CodeKind {
    fn other(self) -> Self {
        match self {
            Self::Invite => Self::Reply,
            Self::Reply => Self::Invite,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Invite => "an invite code",
            Self::Reply => "a reply code",
        }
    }

    /// What a field that takes either kind says about a code of this kind.
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1947: a screen runs it"))]
    pub(crate) fn checked_line(self) -> String {
        format!("This is {}.", self.name())
    }

    /// What a field expecting the other kind says about a code of this kind, worded as
    /// the decoder's refusal.
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1947: a screen runs it"))]
    pub(crate) fn wrong_kind_line(self) -> String {
        CodeError::WrongKind { found: self }.to_string()
    }

    fn offset(self) -> [u8; 2] {
        match self {
            Self::Invite => [0, 0],
            Self::Reply => REPLY_OFFSET,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CodeError {
    /// Too short to be a code, with no `mesh-` prefix to show it was meant as one.
    NotACode,
    TooShort,
    TooLong,
    BadCharacter(char),
    /// A checksum mismatch, or padding bits that no encoder writes.
    Typo,
    WrongKind {
        found: CodeKind,
    },
    UnknownVersion,
}

impl fmt::Display for CodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotACode => write!(
                f,
                "This is not an invite or reply code. Codes start with `mesh-`; check that you copied all of it."
            ),
            Self::TooShort => write!(
                f,
                "This code is cut off. Check that you copied all of it, or ask for it to be sent again."
            ),
            Self::TooLong => write!(
                f,
                "This code is too long. Check that you copied only the code, or ask for it to be sent again."
            ),
            Self::BadCharacter(c) => write!(
                f,
                "This code cannot contain {c:?}. Check it against the code you were sent."
            ),
            Self::Typo => write!(
                f,
                "This code has a typo. Check it against the code you were sent, or ask for it to be sent again."
            ),
            Self::WrongKind { found } => {
                write!(f, "This is {}, not {}.", found.name(), found.other().name())
            }
            Self::UnknownVersion => write!(
                f,
                "This code comes from a newer coyote. Update coyote and try again."
            ),
        }
    }
}

impl std::error::Error for CodeError {}

/// The refusal of `.mesh connect` with an invite code this session made.
pub(crate) const OWN_INVITE_CODE: &str =
    "This is your own invite code: the person you are inviting runs `.mesh connect` with it.";

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        b >>= 1;
        a <<= 1;
        if a & 0b10_0000 != 0 {
            a ^= POLY;
        }
    }
    product
}

fn checksum(kind: CodeKind, data: &[u8; DATA_SYMBOLS]) -> [u8; 2] {
    let (mut c1, mut c2, mut weight) = (0, 0, 1);
    for (i, &value) in data.iter().enumerate() {
        if i % WEIGHT_CYCLE == 0 {
            weight = 1;
        }
        c1 ^= value;
        c2 ^= gf_mul(weight, value);
        weight = gf_mul(weight, ALPHA);
    }
    let [k1, k2] = kind.offset();
    [c1 ^ k1, c2 ^ k2]
}

fn payload(address: &[u8; ADDRESS_LEN], token: &[u8; TOKEN_LEN]) -> [u8; PAYLOAD_LEN] {
    let mut payload = [0; PAYLOAD_LEN];
    payload[0] = CODE_VERSION;
    payload[1..=ADDRESS_LEN].copy_from_slice(address);
    payload[1 + ADDRESS_LEN..].copy_from_slice(token);
    payload
}

/// MSB-first 5-bit groups; the bits past the payload's end are zero.
fn to_symbols(payload: &[u8; PAYLOAD_LEN]) -> [u8; DATA_SYMBOLS] {
    let bit = |i: usize| {
        if i < PAYLOAD_BITS {
            (payload[i / 8] >> (7 - i % 8)) & 1
        } else {
            0
        }
    };
    std::array::from_fn(|k| (0..5).fold(0, |acc, j| (acc << 1) | bit(k * 5 + j)))
}

/// `None` when a padding bit is set, so each payload has one spelling.
fn from_symbols(data: &[u8; DATA_SYMBOLS]) -> Option<[u8; PAYLOAD_LEN]> {
    let pad_mask = (1 << (DATA_SYMBOLS * 5 - PAYLOAD_BITS)) - 1;
    if data[DATA_SYMBOLS - 1] & pad_mask != 0 {
        return None;
    }
    let mut payload = [0; PAYLOAD_LEN];
    for i in 0..PAYLOAD_BITS {
        let bit = (data[i / 5] >> (4 - i % 5)) & 1;
        payload[i / 8] |= bit << (7 - i % 8);
    }
    Some(payload)
}

/// Case-insensitive, with `I` and `L` read as `1` and `O` as `0`, as Crockford base32 has it.
fn symbol_value(c: char) -> Option<u8> {
    let c = match c.to_ascii_uppercase() {
        'I' | 'L' => '1',
        'O' => '0',
        c => c,
    };
    ALPHABET
        .iter()
        .zip(0..)
        .find_map(|(&symbol, value)| (char::from(symbol) == c).then_some(value))
}

fn encode(kind: CodeKind, address: &[u8; ADDRESS_LEN], token: &[u8; TOKEN_LEN]) -> String {
    let data = to_symbols(&payload(address, token));
    let symbols: Vec<char> = data
        .iter()
        .chain(&checksum(kind, &data))
        .map(|&value| char::from(ALPHABET[usize::from(value)]))
        .collect();
    let groups: Vec<String> = symbols
        .chunks(GROUP)
        .map(|group| group.iter().collect())
        .collect();
    format!("{}-{}", PREFIX.to_ascii_lowercase(), groups.join("-"))
}

fn split(code: &[u8; CODE_SYMBOLS]) -> ([u8; DATA_SYMBOLS], [u8; 2]) {
    let mut data = [0; DATA_SYMBOLS];
    data.copy_from_slice(&code[..DATA_SYMBOLS]);
    (data, [code[DATA_SYMBOLS], code[DATA_SYMBOLS + 1]])
}

fn is_unprefixed_code(chars: &[char]) -> bool {
    let Some(values) = chars
        .iter()
        .map(|&c| symbol_value(c))
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    let Ok(code) = <[u8; CODE_SYMBOLS]>::try_from(values) else {
        return false;
    };
    let (data, sent) = split(&code);
    [CodeKind::Invite, CodeKind::Reply]
        .into_iter()
        .any(|kind| checksum(kind, &data) == sent)
}

/// The prefix is settled before the length is counted, so a prefixed code that is cut
/// short is reported as cut off. `mesh` followed by a separator is always the prefix.
/// Four leading symbols spelling MESH without a separator are the prefix unless the
/// symbols already form a whole code whose checksum matches either kind. The flag says
/// whether a prefix was taken off.
fn code_symbols(text: &str) -> (bool, Vec<char>) {
    let is_separator = |c: char| c.is_ascii_whitespace() || c == '-';
    let symbols =
        |text: &str| -> Vec<char> { text.chars().filter(|&c| !is_separator(c)).collect() };
    let text = text.trim_start();
    let spells_prefix = text
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX));
    if spells_prefix && text[PREFIX.len()..].starts_with(is_separator) {
        return (true, symbols(&text[PREFIX.len()..]));
    }
    let mut chars = symbols(text);
    let starts_with_prefix = chars.len() >= PREFIX.len()
        && chars
            .iter()
            .zip(PREFIX.chars())
            .all(|(c, p)| c.eq_ignore_ascii_case(&p));
    let prefixed = starts_with_prefix && !is_unprefixed_code(&chars);
    if prefixed {
        chars.drain(..PREFIX.len());
    }
    (prefixed, chars)
}

fn decode(kind: CodeKind, text: &str) -> Result<([u8; ADDRESS_LEN], [u8; TOKEN_LEN]), CodeError> {
    let (prefixed, symbols) = code_symbols(text);
    let values = symbols
        .iter()
        .map(|&c| symbol_value(c).ok_or(CodeError::BadCharacter(c)))
        .collect::<Result<Vec<u8>, _>>()?;
    let code = <[u8; CODE_SYMBOLS]>::try_from(values).map_err(|values| match values.len() {
        len if len >= CODE_SYMBOLS => CodeError::TooLong,
        _ if prefixed => CodeError::TooShort,
        _ => CodeError::NotACode,
    })?;
    let (data, sent) = split(&code);
    if sent != checksum(kind, &data) {
        return Err(if sent == checksum(kind.other(), &data) {
            CodeError::WrongKind {
                found: kind.other(),
            }
        } else {
            CodeError::Typo
        });
    }
    let payload = from_symbols(&data).ok_or(CodeError::Typo)?;
    if payload[0] != CODE_VERSION {
        return Err(CodeError::UnknownVersion);
    }
    let mut address = [0; ADDRESS_LEN];
    let mut token = [0; TOKEN_LEN];
    address.copy_from_slice(&payload[1..=ADDRESS_LEN]);
    token.copy_from_slice(&payload[1 + ADDRESS_LEN..]);
    Ok((address, token))
}

/// What both kinds carry. The token is a secret: equality is constant-time on it and
/// `Debug` hides it.
struct Parts {
    session_address: [u8; ADDRESS_LEN],
    token: [u8; TOKEN_LEN],
}

impl fmt::Debug for Parts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parts")
            .field("session_address", &hex_lower(&self.session_address))
            .field("token", &format_args!("<hidden>"))
            .finish()
    }
}

impl PartialEq for Parts {
    fn eq(&self, other: &Self) -> bool {
        self.session_address == other.session_address && bool::from(self.token.ct_eq(&other.token))
    }
}

impl Eq for Parts {}

/// Sent by the inviting side; carries its session address.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InviteCode(Parts);

impl InviteCode {
    pub(crate) fn new(session_address: [u8; ADDRESS_LEN], token: [u8; TOKEN_LEN]) -> Self {
        Self(Parts {
            session_address,
            token,
        })
    }

    pub(crate) fn decode(text: &str) -> Result<Self, CodeError> {
        let (session_address, token) = decode(CodeKind::Invite, text)?;
        Ok(Self::new(session_address, token))
    }

    pub(crate) fn session_address(&self) -> &[u8; ADDRESS_LEN] {
        &self.0.session_address
    }

    pub(crate) fn token(&self) -> &[u8; TOKEN_LEN] {
        &self.0.token
    }
}

impl fmt::Display for InviteCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode(
            CodeKind::Invite,
            &self.0.session_address,
            &self.0.token,
        ))
    }
}

/// Sent back by the invited side; carries its own session address and the invite's token.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReplyCode(Parts);

impl ReplyCode {
    pub(crate) fn new(session_address: [u8; ADDRESS_LEN], token: [u8; TOKEN_LEN]) -> Self {
        Self(Parts {
            session_address,
            token,
        })
    }

    pub(crate) fn decode(text: &str) -> Result<Self, CodeError> {
        let (session_address, token) = decode(CodeKind::Reply, text)?;
        Ok(Self::new(session_address, token))
    }

    pub(crate) fn session_address(&self) -> &[u8; ADDRESS_LEN] {
        &self.0.session_address
    }

    pub(crate) fn token(&self) -> &[u8; TOKEN_LEN] {
        &self.0.token
    }
}

impl fmt::Display for ReplyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode(
            CodeKind::Reply,
            &self.0.session_address,
            &self.0.token,
        ))
    }
}

/// Which kind of code `text` is, or the decoder's refusal of it as text. A code of
/// either kind passes, so the refusal is never a wrong kind.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1947: a screen runs it"))]
pub(crate) fn code_check(text: &str) -> Result<CodeKind, String> {
    match decode(CodeKind::Invite, text) {
        Ok(_) => Ok(CodeKind::Invite),
        Err(CodeError::WrongKind { found }) => decode(found, text)
            .map(|_| found)
            .map_err(|err| err.to_string()),
        Err(err) => Err(err.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AcceptOutcome {
    Trusted {
        scope: InviteScope,
        destination_hash: String,
        identity_hash: String,
        change: TrustChange,
        label: Option<String>,
    },
    Refused(AcceptRefusal),
}

/// Every way a reply code can fail to match an open invite (expired, used up, cancelled
/// or never made) gets the one `NoOpenInvite`, whose text is byte-identical in each case,
/// so the words do not tell a guesser which case it hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptRefusal {
    NoOpenInvite,
    OwnSession,
}

impl fmt::Display for AcceptRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoOpenInvite => write!(
                f,
                "That reply code does not match an open invite. Invites expire, get used up and can be cancelled; make a new one with `.mesh invite` and send it to them."
            ),
            Self::OwnSession => write!(
                f,
                "That reply code names this session; a session cannot accept its own invite."
            ),
        }
    }
}

/// Trusts the session `reply` names, as the invite its token opens is scoped, and spends
/// one use of that invite. The trust call runs inside the invite store's lock, so two
/// accepts of a last use cannot both trust; a trust that fails spends nothing and its
/// error comes back unchanged. A trust that succeeds stands even when the invite file
/// cannot then be written: the error comes back and no use is spent.
pub(crate) fn accept_reply(
    invites: &InviteStore,
    trust: &TrustStore,
    mesh: &dyn LiveMesh,
    own_session: &[u8; ADDRESS_LEN],
    reply: &ReplyCode,
    now: SystemTime,
) -> Result<AcceptOutcome> {
    if reply.session_address() == own_session {
        return Ok(AcceptOutcome::Refused(AcceptRefusal::OwnSession));
    }
    let destination_hash = hex_lower(reply.session_address());
    let redeemed = invites.redeem(reply.token(), now, |record| {
        let (identity_hash, change) = match record.scope {
            InviteScope::Session => {
                let outcome = trust.trust_destination(
                    mesh,
                    &destination_hash,
                    TrustOptions::default(),
                    now,
                )?;
                (outcome.identity_hash, outcome.change)
            }
            InviteScope::User => {
                let identity_hash = seen_identity(mesh, &destination_hash)?;
                let change =
                    trust.trust_identity(mesh, &identity_hash, TrustOptions::default(), now)?;
                (identity_hash, change)
            }
        };
        Ok(AcceptOutcome::Trusted {
            scope: record.scope,
            destination_hash: destination_hash.clone(),
            identity_hash,
            change,
            label: record.label.clone(),
        })
    })?;
    Ok(match redeemed {
        Redeemed::NoOpenInvite => AcceptOutcome::Refused(AcceptRefusal::NoOpenInvite),
        Redeemed::Spent(outcome) => outcome,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ConnectOutcome {
    pub(crate) trusted: ConnectTrust,
    /// Carries this session's address and the invite's token, for the inviter to enter.
    pub(crate) reply: ReplyCode,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConnectTrust {
    Session(TrustOutcome),
    User {
        identity_hash: String,
        change: TrustChange,
    },
}

/// Trusts the session `invite` names, or with `InviteScope::User` every session of its
/// user, and returns the reply code that lets the inviter trust this session back. A
/// trust that fails, a blocked user's included, comes back as the trust path's error.
pub(crate) fn connect(
    trust: &TrustStore,
    mesh: &dyn LiveMesh,
    own_session: &[u8; ADDRESS_LEN],
    invite: &InviteCode,
    scope: InviteScope,
    now: SystemTime,
) -> Result<ConnectOutcome> {
    let destination_hash = hex_lower(invite.session_address());
    if invite.session_address() == own_session {
        bail!(OWN_INVITE_CODE);
    }
    let trusted = match scope {
        InviteScope::Session => ConnectTrust::Session(trust.trust_destination(
            mesh,
            &destination_hash,
            TrustOptions::default(),
            now,
        )?),
        InviteScope::User => {
            let identity_hash = seen_identity(mesh, &destination_hash)?;
            let change =
                trust.trust_identity(mesh, &identity_hash, TrustOptions::default(), now)?;
            ConnectTrust::User {
                identity_hash,
                change,
            }
        }
    };
    Ok(ConnectOutcome {
        trusted,
        reply: ReplyCode::new(*own_session, *invite.token()),
    })
}

/// The user ID the peer table proves for `destination_hash`. Only a row whose destination
/// derives from it counts: the user ID column alone is what the peer claimed.
fn seen_identity(mesh: &dyn LiveMesh, destination_hash: &str) -> Result<String> {
    let peers = mesh.peers().ok_or_else(|| anyhow!(MESH_OFF))?;
    match peers.get(destination_hash) {
        Some(record) if row_derives(&record) => Ok(record.identity_hash),
        _ => bail!(
            "Session {destination_hash} has not been seen online with what proves its user ID, so its user cannot be trusted yet. Run `.mesh people list` to see the sessions you have seen, and try again once it is there."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::decode_hex;
    use crate::mesh::invites::NewInvite;
    use crate::mesh::peers::{PeerSighting, PeerTable};
    use crate::mesh::test_support::{Announced, MeshOn, TempDir, announced, t_epoch};
    use crate::mesh::trust::IdentityStanding;
    use parking_lot::Mutex;
    use std::fs;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    struct SplitMix(u64);

    impl SplitMix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn bytes<const N: usize>(&mut self) -> [u8; N] {
            std::array::from_fn(|_| self.next().to_le_bytes()[0])
        }
    }

    const KINDS: [CodeKind; 2] = [CodeKind::Invite, CodeKind::Reply];

    fn random_parts(rng: &mut SplitMix) -> ([u8; ADDRESS_LEN], [u8; TOKEN_LEN]) {
        (rng.bytes(), rng.bytes())
    }

    /// The code's symbols alone: no prefix and no separators.
    fn bare(code: &str) -> Vec<char> {
        code["mesh-".len()..]
            .chars()
            .filter(|&c| c != '-')
            .collect()
    }

    fn data_with_checksum(kind: CodeKind, data: &[u8; DATA_SYMBOLS]) -> String {
        data.iter()
            .chain(&checksum(kind, data))
            .map(|&v| char::from(ALPHABET[usize::from(v)]))
            .collect()
    }

    #[test]
    fn golden_codes_are_pinned_and_decode_back() {
        let address: [u8; ADDRESS_LEN] = std::array::from_fn(|i| i as u8);
        let token: [u8; TOKEN_LEN] = std::array::from_fn(|i| 0xA0 + i as u8);
        let invite = InviteCode::new(address, token).to_string();
        let reply = ReplyCode::new(address, token).to_string();
        assert_eq!(
            invite,
            "mesh-0400-20G3-0G2G-C1R8-1450-P30D-1R7T-18D2-MEJA-B9N7-N2MG-HY"
        );
        assert_eq!(
            reply,
            "mesh-0400-20G3-0G2G-C1R8-1450-P30D-1R7T-18D2-MEJA-B9N7-N2MG-GC"
        );
        assert_eq!(
            InviteCode::decode(&invite),
            Ok(InviteCode::new(address, token))
        );
        assert_eq!(
            ReplyCode::decode(&reply),
            Ok(ReplyCode::new(address, token))
        );
    }

    #[test]
    fn every_spelling_of_a_code_round_trips() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0001);
        for _ in 0..300 {
            let (address, token) = random_parts(&mut rng);
            for kind in KINDS {
                let code = encode(kind, &address, &token);
                let symbols: String = bare(&code).into_iter().collect();
                let spaced = code.replace('-', " ");
                let lower = code.to_lowercase();
                let lookalikes = code["mesh-".len()..].replace('1', "l").replace('0', "O");
                let lookalikes_upper_i = code.replace('1', "I");
                for text in [
                    &code,
                    &symbols,
                    &spaced,
                    &lower,
                    &lookalikes,
                    &lookalikes_upper_i,
                    &format!("  {code}\n"),
                ] {
                    assert_eq!(decode(kind, text), Ok((address, token)), "{text}");
                }
            }
        }
    }

    #[test]
    fn every_single_symbol_substitution_is_a_typo() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0002);
        for _ in 0..12 {
            let (address, token) = random_parts(&mut rng);
            for kind in KINDS {
                let symbols = bare(&encode(kind, &address, &token));
                for position in 0..CODE_SYMBOLS {
                    let mut corrupt = symbols.clone();
                    for &replacement in ALPHABET {
                        let replacement = char::from(replacement);
                        if replacement == symbols[position] {
                            continue;
                        }
                        corrupt[position] = replacement;
                        let text: String = corrupt.iter().collect();
                        assert_eq!(decode(kind, &text), Err(CodeError::Typo), "{text}");
                    }
                    for bad in ['U', 'u', '.', '#', '!', '*'] {
                        corrupt[position] = bad;
                        let text: String = corrupt.iter().collect();
                        assert_eq!(
                            decode(kind, &text),
                            Err(CodeError::BadCharacter(bad)),
                            "{text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn every_adjacent_swap_of_differing_symbols_is_refused() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0003);
        for _ in 0..100 {
            let (address, token) = random_parts(&mut rng);
            for kind in KINDS {
                let symbols = bare(&encode(kind, &address, &token));
                for i in 0..CODE_SYMBOLS - 1 {
                    if symbols[i] == symbols[i + 1] {
                        continue;
                    }
                    let mut swapped = symbols.clone();
                    swapped.swap(i, i + 1);
                    let text: String = swapped.iter().collect();
                    assert_eq!(decode(kind, &text), Err(CodeError::Typo), "{text}");
                }
            }
        }
    }

    #[test]
    fn truncated_and_overlong_codes_are_refused() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0004);
        for _ in 0..50 {
            let (address, token) = random_parts(&mut rng);
            for kind in KINDS {
                let code = encode(kind, &address, &token);
                let symbols = bare(&code);
                for len in 0..CODE_SYMBOLS {
                    let text: String = symbols[..len].iter().collect();
                    assert_eq!(decode(kind, &text), Err(CodeError::NotACode), "{text}");
                    let prefixed = format!("mesh-{text}");
                    assert_eq!(
                        decode(kind, &prefixed),
                        Err(CodeError::TooShort),
                        "{prefixed}"
                    );
                }
                for position in 0..CODE_SYMBOLS {
                    let mut dropped = symbols.clone();
                    dropped.remove(position);
                    let text: String = dropped.iter().collect();
                    let prefixed = format!("mesh-{text}");
                    assert_eq!(decode(kind, &text), Err(CodeError::NotACode), "{text}");
                    assert_eq!(
                        decode(kind, &prefixed),
                        Err(CodeError::TooShort),
                        "{prefixed}"
                    );
                }
                assert_eq!(decode(kind, &format!("{code}0")), Err(CodeError::TooLong));
                let doubled = format!("mesh-{code}");
                assert_eq!(decode(kind, &doubled), Err(CodeError::TooLong));
            }
        }
    }

    /// Short text with no `mesh-` prefix reads as no code at all; with the prefix it is a
    /// code cut off.
    #[test]
    fn short_text_without_the_prefix_is_not_a_code_and_with_it_is_cut_off() {
        for text in ["hello", "abc 123", "0400-20G3"] {
            let err = InviteCode::decode(text).unwrap_err();
            assert_eq!(
                err.to_string(),
                "This is not an invite or reply code. Codes start with `mesh-`; check that you copied all of it.",
                "{text}"
            );
        }
        for text in ["mesh-0400-20G3", "MESH-0400", "mesh 0400", "Mesh0400"] {
            let err = InviteCode::decode(text).unwrap_err();
            assert_eq!(
                err.to_string(),
                "This code is cut off. Check that you copied all of it, or ask for it to be sent again.",
                "{text}"
            );
        }
    }

    #[test]
    fn a_prefixed_code_cut_short_at_the_end_is_refused_as_cut_off() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0009);
        for _ in 0..20 {
            let (address, token) = random_parts(&mut rng);
            for kind in KINDS {
                let code = encode(kind, &address, &token);
                let symbols: String = bare(&code).into_iter().collect();
                let unseparated = format!("mesh{symbols}");
                for k in 1..=CODE_SYMBOLS {
                    let mut grouped: Vec<char> = code.chars().collect();
                    let mut dropped = 0;
                    while dropped < k {
                        if grouped.pop() != Some('-') {
                            dropped += 1;
                        }
                    }
                    let grouped: String = grouped.into_iter().collect();
                    let unseparated = &unseparated[..unseparated.len() - k];
                    for text in [grouped.as_str(), unseparated] {
                        assert_eq!(decode(kind, text), Err(CodeError::TooShort), "{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_code_of_the_other_kind_is_refused_as_such() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0005);
        for _ in 0..100 {
            let (address, token) = random_parts(&mut rng);
            let invite = InviteCode::new(address, token).to_string();
            let reply = ReplyCode::new(address, token).to_string();
            assert_eq!(
                ReplyCode::decode(&invite),
                Err(CodeError::WrongKind {
                    found: CodeKind::Invite
                })
            );
            assert_eq!(
                InviteCode::decode(&reply),
                Err(CodeError::WrongKind {
                    found: CodeKind::Reply
                })
            );
        }
        assert_eq!(
            CodeError::WrongKind {
                found: CodeKind::Reply
            }
            .to_string(),
            "This is a reply code, not an invite code."
        );
    }

    #[test]
    fn reply_offset_is_the_one_ratio_no_data_weight_takes() {
        let [k1, k2] = REPLY_OFFSET;
        assert_eq!(k1, 1);
        let mut weight = 1;
        for _ in 0..WEIGHT_CYCLE {
            assert_ne!(weight, k2);
            weight = gf_mul(weight, ALPHA);
        }
        assert_eq!(weight, k2);
        assert_eq!(gf_mul(weight, ALPHA), 1);
    }

    #[test]
    fn nonzero_padding_is_refused_even_with_a_valid_checksum() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0006);
        let (address, token) = random_parts(&mut rng);
        let mut data = to_symbols(&payload(&address, &token));
        for pad in 1..16 {
            data[DATA_SYMBOLS - 1] = (data[DATA_SYMBOLS - 1] & !0b1111) | pad;
            for kind in KINDS {
                let text = data_with_checksum(kind, &data);
                assert_eq!(decode(kind, &text), Err(CodeError::Typo), "{text}");
            }
        }
    }

    #[test]
    fn an_unknown_version_is_refused_with_a_valid_checksum() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0007);
        let (address, token) = random_parts(&mut rng);
        let mut bytes = payload(&address, &token);
        bytes[0] = CODE_VERSION + 1;
        let data = to_symbols(&bytes);
        for kind in KINDS {
            let text = data_with_checksum(kind, &data);
            assert_eq!(decode(kind, &text), Err(CodeError::UnknownVersion));
        }
    }

    #[test]
    fn code_check_names_either_kind_and_refuses_with_the_decoders_words() {
        let address: [u8; ADDRESS_LEN] = std::array::from_fn(|i| i as u8);
        let token: [u8; TOKEN_LEN] = std::array::from_fn(|i| 0xA0 + i as u8);
        let invite = InviteCode::new(address, token).to_string();
        let reply = ReplyCode::new(address, token).to_string();
        assert_eq!(code_check(&invite), Ok(CodeKind::Invite));
        assert_eq!(code_check(&reply), Ok(CodeKind::Reply));
        assert_eq!(code_check(&reply.replace('-', " ")), Ok(CodeKind::Reply));

        let mut bytes = payload(&address, &token);
        bytes[0] = CODE_VERSION + 1;
        let newer = to_symbols(&bytes);
        let typo = format!("{}Z", &invite[..invite.len() - 1]);
        for (text, error) in [
            ("hello".to_string(), CodeError::NotACode),
            ("mesh-0400-20G3".to_string(), CodeError::TooShort),
            (format!("{invite}0"), CodeError::TooLong),
            (invite.replace('0', "U"), CodeError::BadCharacter('U')),
            (typo, CodeError::Typo),
            (
                data_with_checksum(CodeKind::Invite, &newer),
                CodeError::UnknownVersion,
            ),
            (
                data_with_checksum(CodeKind::Reply, &newer),
                CodeError::UnknownVersion,
            ),
        ] {
            assert_eq!(code_check(&text), Err(error.to_string()), "{text}");
        }
    }

    #[test]
    fn a_code_kind_words_its_check_and_its_wrong_kind_refusal() {
        assert_eq!(CodeKind::Invite.checked_line(), "This is an invite code.");
        assert_eq!(CodeKind::Reply.checked_line(), "This is a reply code.");
        assert_eq!(
            CodeKind::Reply.wrong_kind_line(),
            "This is a reply code, not an invite code."
        );
        assert_eq!(
            CodeKind::Invite.wrong_kind_line(),
            "This is an invite code, not a reply code."
        );
    }

    #[test]
    fn debug_shows_the_address_and_hides_the_token_and_the_code() {
        let mut rng = SplitMix(0x1A71_7E00_0000_0008);
        let (address, token) = random_parts(&mut rng);
        let invite = InviteCode::new(address, token);
        let reply = ReplyCode::new(address, token);
        for (debug, code) in [
            (format!("{invite:?}"), invite.to_string()),
            (format!("{reply:?}"), reply.to_string()),
        ] {
            assert!(debug.contains(&hex_lower(&address)), "{debug}");
            assert!(debug.contains("<hidden>"), "{debug}");
            assert!(!debug.contains(&hex_lower(&token)), "{debug}");
            assert!(!debug.contains(&code), "{debug}");
            assert!(!debug.contains(&code[code.len() - 10..]), "{debug}");
        }
    }

    #[test]
    fn equality_compares_address_and_token() {
        let address = [7; ADDRESS_LEN];
        let token = [9; TOKEN_LEN];
        let code = InviteCode::new(address, token);
        assert_eq!(code, InviteCode::new(address, token));
        assert_ne!(code, InviteCode::new(address, [8; TOKEN_LEN]));
        assert_ne!(code, InviteCode::new([6; ADDRESS_LEN], token));
        assert_eq!(code.session_address(), &address);
        assert_eq!(code.token(), &token);
        let reply = ReplyCode::new(address, token);
        assert_eq!(reply.session_address(), &address);
        assert_eq!(reply.token(), &token);
    }

    const OWN_SESSION: [u8; ADDRESS_LEN] = [0xee; ADDRESS_LEN];
    const NO_OPEN_INVITE: &str = "That reply code does not match an open invite. Invites expire, get used up and can be cancelled; make a new one with `.mesh invite` and send it to them.";

    /// The inviting session: its invites, its trust list and the sessions it has seen.
    struct Inviter {
        invites: InviteStore,
        trust: TrustStore,
        mesh: MeshOn,
        _tmp: TempDir,
    }

    impl Inviter {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let peers = PeerTable::load(tmp.path.join("peers.json"), t_epoch(1_000)).unwrap();
            Self {
                invites: InviteStore::new(&tmp.path),
                trust: TrustStore::open(&tmp.path).unwrap(),
                mesh: MeshOn(Arc::new(peers), Mutex::new(Vec::new())),
                _tmp: tmp,
            }
        }

        fn invite(&self, scope: InviteScope, uses: u32, lifetime_secs: u64) -> [u8; TOKEN_LEN] {
            let new = NewInvite {
                scope,
                lifetime: Duration::from_secs(lifetime_secs),
                uses,
                label: Some("for Bob".to_string()),
            };
            *self
                .invites
                .create(OWN_SESSION, new, t_epoch(1_000))
                .unwrap()
                .token()
        }

        fn seen(&self, peer: &Announced) {
            self.mesh.0.observe(
                PeerSighting {
                    destination_hash: peer.destination_hash.clone(),
                    identity_hash: peer.identity_hash.clone(),
                    name_hash: peer.name_hash.clone(),
                    public_key: None,
                    display_name: Some("Bob".to_string()),
                    protocol_version: 1,
                },
                t_epoch(1_000),
            );
        }

        fn accept(
            &self,
            session_address: [u8; ADDRESS_LEN],
            token: [u8; TOKEN_LEN],
            now: SystemTime,
        ) -> Result<AcceptOutcome> {
            accept_reply(
                &self.invites,
                &self.trust,
                &self.mesh,
                &OWN_SESSION,
                &ReplyCode::new(session_address, token),
                now,
            )
        }

        fn invite_bytes(&self) -> Option<Vec<u8>> {
            fs::read(self.invites.path()).ok()
        }

        fn uses_left(&self) -> Vec<u32> {
            self.invites
                .list(t_epoch(1_100))
                .unwrap()
                .iter()
                .map(|record| record.uses_left)
                .collect()
        }

        fn standing(&self, peer: &Announced) -> IdentityStanding {
            self.trust.identity_standing(&peer.identity_hash)
        }
    }

    fn address_of(peer: &Announced) -> [u8; ADDRESS_LEN] {
        decode_hex(&peer.destination_hash)
            .unwrap()
            .try_into()
            .unwrap()
    }

    fn trusted(scope: InviteScope, peer: &Announced) -> AcceptOutcome {
        AcceptOutcome::Trusted {
            scope,
            destination_hash: peer.destination_hash.clone(),
            identity_hash: peer.identity_hash.clone(),
            change: TrustChange::Added,
            label: Some("for Bob".to_string()),
        }
    }

    #[test]
    fn a_reply_to_any_invite_that_is_not_open_gets_the_one_refusal_and_trusts_nobody() {
        let fx = Inviter::new("accept-not-open");
        let peer = announced("alpha");
        let other = announced("beta");
        fx.seen(&peer);
        fx.seen(&other);
        let expired = fx.invite(InviteScope::Session, 1, 100);
        let cancelled = fx.invite(InviteScope::Session, 1, 600);
        let used_up = fx.invite(InviteScope::User, 1, 600);
        fx.invite(InviteScope::Session, 1, 600);
        assert!(fx.invites.cancel(&cancelled, t_epoch(1_000)).unwrap());
        fx.accept(address_of(&other), used_up, t_epoch(1_000))
            .unwrap();

        for (name, token, now, prunes) in [
            ("unknown", [0x5a; TOKEN_LEN], t_epoch(1_050), false),
            ("cancelled", cancelled, t_epoch(1_050), false),
            ("used up", used_up, t_epoch(1_050), false),
            ("expired", expired, t_epoch(1_200), true),
        ] {
            let bytes = fx.invite_bytes();
            let open = fx.invites.list(now).unwrap();

            let outcome = fx.accept(address_of(&peer), token, now).unwrap();

            assert_eq!(
                outcome,
                AcceptOutcome::Refused(AcceptRefusal::NoOpenInvite),
                "{name}"
            );
            assert_eq!(AcceptRefusal::NoOpenInvite.to_string(), NO_OPEN_INVITE);
            assert_eq!(fx.invites.list(now).unwrap(), open, "{name}");
            if !prunes {
                assert_eq!(fx.invite_bytes(), bytes, "{name}");
            }
            assert_eq!(fx.standing(&peer), IdentityStanding::Unknown, "{name}");
            assert!(
                !fx.trust
                    .is_trusted_destination(&peer.identity_hash, &peer.destination_hash),
                "{name}"
            );
        }
    }

    #[test]
    fn a_session_invite_trusts_the_session_and_spends_one_use() {
        let fx = Inviter::new("accept-session");
        let (first, second) = (announced("alpha"), announced("beta"));
        fx.seen(&first);
        fx.seen(&second);
        let shared = fx.invite(InviteScope::Session, 2, 600);
        let single = fx.invite(InviteScope::Session, 1, 600);

        assert_eq!(
            fx.accept(address_of(&first), shared, t_epoch(1_100))
                .unwrap(),
            trusted(InviteScope::Session, &first)
        );
        assert_eq!(fx.uses_left(), [1, 1]);
        assert_eq!(
            fx.accept(address_of(&second), single, t_epoch(1_100))
                .unwrap(),
            trusted(InviteScope::Session, &second)
        );
        assert_eq!(fx.uses_left(), [1]);

        for peer in [&first, &second] {
            assert!(
                fx.trust
                    .is_trusted_destination(&peer.identity_hash, &peer.destination_hash)
            );
            assert_eq!(
                fx.standing(peer),
                IdentityStanding::Trusted {
                    all_destinations: false
                }
            );
        }
    }

    #[test]
    fn a_user_invite_trusts_the_user_for_all_their_sessions() {
        let fx = Inviter::new("accept-user");
        let peer = announced("alpha");
        fx.seen(&peer);
        let token = fx.invite(InviteScope::User, 1, 600);

        assert_eq!(
            fx.accept(address_of(&peer), token, t_epoch(1_100)).unwrap(),
            trusted(InviteScope::User, &peer)
        );
        assert_eq!(
            fx.standing(&peer),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );
        assert!(fx.uses_left().is_empty());
    }

    #[test]
    fn a_reply_naming_this_session_is_refused_before_the_invite_is_read() {
        let fx = Inviter::new("accept-own");
        let token = fx.invite(InviteScope::Session, 1, 600);
        let bytes = fx.invite_bytes();

        let outcome = fx.accept(OWN_SESSION, token, t_epoch(1_100)).unwrap();

        assert_eq!(outcome, AcceptOutcome::Refused(AcceptRefusal::OwnSession));
        assert_eq!(
            AcceptRefusal::OwnSession.to_string(),
            "That reply code names this session; a session cannot accept its own invite."
        );
        assert_eq!(fx.invite_bytes(), bytes);
        assert_eq!(fx.uses_left(), [1]);
    }

    #[test]
    fn a_blocked_user_keeps_the_trust_refusal_and_spends_no_use() {
        for scope in [InviteScope::Session, InviteScope::User] {
            let fx = Inviter::new("accept-blocked");
            let peer = announced("alpha");
            fx.seen(&peer);
            fx.trust
                .block_identity(&fx.mesh, &peer.identity_hash, None, t_epoch(1_000))
                .unwrap();
            let direct = match scope {
                InviteScope::Session => fx
                    .trust
                    .trust_destination(
                        &fx.mesh,
                        &peer.destination_hash,
                        TrustOptions::default(),
                        t_epoch(1_000),
                    )
                    .map(|_| ()),
                InviteScope::User => fx
                    .trust
                    .trust_identity(
                        &fx.mesh,
                        &peer.identity_hash,
                        TrustOptions::default(),
                        t_epoch(1_000),
                    )
                    .map(|_| ()),
            }
            .unwrap_err()
            .to_string();
            let token = fx.invite(scope, 1, 600);
            let bytes = fx.invite_bytes();

            let err = fx
                .accept(address_of(&peer), token, t_epoch(1_100))
                .unwrap_err();

            assert_eq!(err.to_string(), direct, "{scope:?}");
            assert!(
                direct.contains(&format!(
                    "Run `.mesh access unblock user {}` first",
                    peer.identity_hash
                )),
                "{direct}"
            );
            assert_eq!(fx.invite_bytes(), bytes, "{scope:?}");
            assert_eq!(fx.standing(&peer), IdentityStanding::Blocked, "{scope:?}");
        }
    }

    #[test]
    fn a_session_not_seen_is_refused_and_spends_no_use() {
        for scope in [InviteScope::Session, InviteScope::User] {
            let fx = Inviter::new("accept-unseen");
            let peer = announced("alpha");
            let token = fx.invite(scope, 1, 600);
            let bytes = fx.invite_bytes();

            let err = fx
                .accept(address_of(&peer), token, t_epoch(1_100))
                .unwrap_err();

            assert!(
                err.to_string().starts_with(&format!(
                    "Session {} has not been seen",
                    peer.destination_hash
                )),
                "{err}"
            );
            assert_eq!(fx.invite_bytes(), bytes, "{scope:?}");
            assert_eq!(fx.standing(&peer), IdentityStanding::Unknown, "{scope:?}");
        }
    }

    #[test]
    fn a_user_invite_refuses_a_seen_row_whose_user_id_is_only_claimed() {
        let fx = Inviter::new("accept-claimed");
        let (peer, claimed) = (announced("alpha"), announced("beta"));
        fx.seen(&Announced {
            destination_hash: peer.destination_hash.clone(),
            identity_hash: claimed.identity_hash.clone(),
            name_hash: peer.name_hash.clone(),
        });
        let token = fx.invite(InviteScope::User, 1, 600);
        let bytes = fx.invite_bytes();

        let err = fx
            .accept(address_of(&peer), token, t_epoch(1_100))
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Session {} has not been seen online with what proves its user ID, so its user cannot be trusted yet. Run `.mesh people list` to see the sessions you have seen, and try again once it is there.",
                peer.destination_hash
            )
        );
        assert_eq!(fx.invite_bytes(), bytes);
        assert_eq!(fx.standing(&claimed), IdentityStanding::Unknown);
    }

    #[test]
    fn two_replies_racing_for_a_last_use_trust_one_session() {
        let fx = Inviter::new("accept-race");
        let racers = [announced("alpha"), announced("beta")];
        for peer in &racers {
            fx.seen(peer);
        }
        let token = fx.invite(InviteScope::Session, 1, 600);
        let start = Barrier::new(2);

        let mut outcomes: Vec<AcceptOutcome> = std::thread::scope(|scope| {
            let handles: Vec<_> = racers
                .iter()
                .map(|peer| {
                    let (fx, start) = (&fx, &start);
                    scope.spawn(move || {
                        start.wait();
                        fx.accept(address_of(peer), token, t_epoch(1_100)).unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        outcomes.sort_by_key(|outcome| matches!(outcome, AcceptOutcome::Trusted { .. }));

        assert_eq!(
            outcomes[0],
            AcceptOutcome::Refused(AcceptRefusal::NoOpenInvite)
        );
        let AcceptOutcome::Trusted { identity_hash, .. } = &outcomes[1] else {
            panic!("no reply was trusted: {outcomes:?}");
        };
        let trusted: Vec<&Announced> = racers
            .iter()
            .filter(|peer| fx.standing(peer) != IdentityStanding::Unknown)
            .collect();
        assert_eq!(trusted.len(), 1);
        assert_eq!(&trusted[0].identity_hash, identity_hash);
        assert!(fx.uses_left().is_empty());
    }

    const INVITE_TOKEN: [u8; TOKEN_LEN] = [0x3c; TOKEN_LEN];

    /// This session entering an invite from the session at `address`.
    fn connect_to(
        fx: &Inviter,
        address: [u8; ADDRESS_LEN],
        scope: InviteScope,
    ) -> Result<ConnectOutcome> {
        connect(
            &fx.trust,
            &fx.mesh,
            &OWN_SESSION,
            &InviteCode::new(address, INVITE_TOKEN),
            scope,
            t_epoch(1_100),
        )
    }

    #[test]
    fn connect_at_session_scope_trusts_the_session_and_replies_with_this_address() {
        let fx = Inviter::new("connect-session");
        let peer = announced("alpha");
        fx.seen(&peer);

        let outcome = connect_to(&fx, address_of(&peer), InviteScope::Session).unwrap();

        let ConnectTrust::Session(trusted) = &outcome.trusted else {
            panic!("not a session trust: {outcome:?}");
        };
        assert_eq!(trusted.destination_hash, peer.destination_hash);
        assert_eq!(trusted.identity_hash, peer.identity_hash);
        assert_eq!(trusted.change, TrustChange::Added);
        assert_eq!(
            fx.standing(&peer),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert!(
            fx.trust
                .is_trusted_destination(&peer.identity_hash, &peer.destination_hash)
        );
        assert_eq!(
            ReplyCode::decode(&outcome.reply.to_string()),
            Ok(ReplyCode::new(OWN_SESSION, INVITE_TOKEN))
        );
    }

    #[test]
    fn connect_at_user_scope_trusts_every_session_of_the_user() {
        let fx = Inviter::new("connect-user");
        let peer = announced("alpha");
        fx.seen(&peer);

        let outcome = connect_to(&fx, address_of(&peer), InviteScope::User).unwrap();

        assert_eq!(
            outcome,
            ConnectOutcome {
                trusted: ConnectTrust::User {
                    identity_hash: peer.identity_hash.clone(),
                    change: TrustChange::Added,
                },
                reply: ReplyCode::new(OWN_SESSION, INVITE_TOKEN),
            }
        );
        assert_eq!(
            fx.standing(&peer),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );
    }

    #[test]
    fn connect_outcome_debug_shows_neither_the_token_nor_the_reply_code() {
        let fx = Inviter::new("connect-debug");
        let peer = announced("alpha");
        fx.seen(&peer);
        for scope in [InviteScope::Session, InviteScope::User] {
            let outcome = connect_to(&fx, address_of(&peer), scope).unwrap();
            let debug = format!("{outcome:?}");
            let code = outcome.reply.to_string();

            assert!(debug.contains("<hidden>"), "{debug}");
            assert!(!debug.contains(&hex_lower(&INVITE_TOKEN)), "{debug}");
            assert!(!debug.contains(&code), "{debug}");
            assert!(!debug.contains(&code[code.len() - 10..]), "{debug}");
        }
    }

    #[test]
    fn connect_to_an_invite_naming_this_session_is_refused_and_trusts_nothing() {
        for scope in [InviteScope::Session, InviteScope::User] {
            let fx = Inviter::new("connect-own");

            let err = connect_to(&fx, OWN_SESSION, scope).unwrap_err();

            assert_eq!(
                err.to_string(),
                "This is your own invite code: the person you are inviting runs `.mesh connect` with it.",
                "{scope:?}"
            );
            assert!(fx.trust.records().is_empty(), "{scope:?}");
        }
    }

    #[test]
    fn connect_to_a_blocked_user_keeps_the_trust_refusal_and_trusts_nothing() {
        for scope in [InviteScope::Session, InviteScope::User] {
            let fx = Inviter::new("connect-blocked");
            let peer = announced("alpha");
            fx.seen(&peer);
            fx.trust
                .block_identity(&fx.mesh, &peer.identity_hash, None, t_epoch(1_000))
                .unwrap();
            let direct = match scope {
                InviteScope::Session => fx
                    .trust
                    .trust_destination(
                        &fx.mesh,
                        &peer.destination_hash,
                        TrustOptions::default(),
                        t_epoch(1_000),
                    )
                    .map(|_| ()),
                InviteScope::User => fx
                    .trust
                    .trust_identity(
                        &fx.mesh,
                        &peer.identity_hash,
                        TrustOptions::default(),
                        t_epoch(1_000),
                    )
                    .map(|_| ()),
            }
            .unwrap_err()
            .to_string();
            let records = fx.trust.records();

            let err = connect_to(&fx, address_of(&peer), scope).unwrap_err();

            assert_eq!(err.to_string(), direct, "{scope:?}");
            assert!(
                direct.contains(&format!(
                    "Run `.mesh access unblock user {}` first",
                    peer.identity_hash
                )),
                "{direct}"
            );
            assert_eq!(fx.trust.records(), records, "{scope:?}");
            assert_eq!(fx.standing(&peer), IdentityStanding::Blocked, "{scope:?}");
        }
    }

    #[test]
    fn connect_to_a_session_not_seen_is_refused_and_trusts_nothing() {
        for scope in [InviteScope::Session, InviteScope::User] {
            let fx = Inviter::new("connect-unseen");
            let peer = announced("alpha");

            let err = connect_to(&fx, address_of(&peer), scope).unwrap_err();

            assert!(
                err.to_string().starts_with(&format!(
                    "Session {} has not been seen",
                    peer.destination_hash
                )),
                "{scope:?}: {err}"
            );
            assert!(fx.trust.records().is_empty(), "{scope:?}");
        }
    }
}
