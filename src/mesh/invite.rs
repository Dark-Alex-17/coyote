//! Invite and reply codes: a session address and a one-time token written as Crockford
//! base32 with a two-symbol checksum, so a code read aloud or retyped by hand decodes to
//! exactly what was sent or is refused with a reason.

use crate::mesh::hex_lower;

use std::fmt;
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

    fn offset(self) -> [u8; 2] {
        match self {
            Self::Invite => [0, 0],
            Self::Reply => REPLY_OFFSET,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CodeError {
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
/// symbols already form a whole code whose checksum matches either kind.
fn code_symbols(text: &str) -> Vec<char> {
    let is_separator = |c: char| c.is_ascii_whitespace() || c == '-';
    let symbols =
        |text: &str| -> Vec<char> { text.chars().filter(|&c| !is_separator(c)).collect() };
    let text = text.trim_start();
    let spells_prefix = text
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX));
    if spells_prefix && text[PREFIX.len()..].starts_with(is_separator) {
        return symbols(&text[PREFIX.len()..]);
    }
    let mut chars = symbols(text);
    let starts_with_prefix = chars.len() >= PREFIX.len()
        && chars
            .iter()
            .zip(PREFIX.chars())
            .all(|(c, p)| c.eq_ignore_ascii_case(&p));
    if starts_with_prefix && !is_unprefixed_code(&chars) {
        chars.drain(..PREFIX.len());
    }
    chars
}

fn decode(kind: CodeKind, text: &str) -> Result<([u8; ADDRESS_LEN], [u8; TOKEN_LEN]), CodeError> {
    let values = code_symbols(text)
        .iter()
        .map(|&c| symbol_value(c).ok_or(CodeError::BadCharacter(c)))
        .collect::<Result<Vec<u8>, _>>()?;
    let code = <[u8; CODE_SYMBOLS]>::try_from(values).map_err(|values| {
        if values.len() < CODE_SYMBOLS {
            CodeError::TooShort
        } else {
            CodeError::TooLong
        }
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

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "until the mesh connect command decodes it")
    )]
    pub(crate) fn decode(text: &str) -> Result<Self, CodeError> {
        let (session_address, token) = decode(CodeKind::Invite, text)?;
        Ok(Self::new(session_address, token))
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "until the mesh connect command reads it")
    )]
    pub(crate) fn session_address(&self) -> &[u8; ADDRESS_LEN] {
        &self.0.session_address
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "until the mesh connect command reads it")
    )]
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

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "until the mesh invite accept command decodes it")
    )]
    pub(crate) fn decode(text: &str) -> Result<Self, CodeError> {
        let (session_address, token) = decode(CodeKind::Reply, text)?;
        Ok(Self::new(session_address, token))
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "until the accept core reads it")
    )]
    pub(crate) fn session_address(&self) -> &[u8; ADDRESS_LEN] {
        &self.0.session_address
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "until the accept core reads it")
    )]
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

#[cfg(test)]
mod tests {
    use super::*;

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
                    assert_eq!(decode(kind, &text), Err(CodeError::TooShort), "{text}");
                }
                for position in 0..CODE_SYMBOLS {
                    let mut dropped = symbols.clone();
                    dropped.remove(position);
                    let text: String = dropped.iter().collect();
                    let prefixed = format!("mesh-{text}");
                    assert_eq!(decode(kind, &text), Err(CodeError::TooShort), "{text}");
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
}
