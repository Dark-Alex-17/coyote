//! Inline LaTeX written out on one line of Unicode: Greek letters and
//! symbols as their characters, scripts as superscript or subscript
//! characters, fractions as `a/b` and roots after a radical sign. A
//! formula with a command this does not know is not written out at all,
//! so the caller can draw it another way or show its source.

use super::math_render::MAX_NESTING;
use std::iter::Peekable;
use std::str::Chars;

/// Commands, without their backslash, that stand for a fixed piece of
/// text. An empty one, like a sizing command before a delimiter, draws
/// nothing.
const SYMBOLS: &[(&str, &str)] = &[
    ("alpha", "α"),
    ("beta", "β"),
    ("gamma", "γ"),
    ("delta", "δ"),
    ("epsilon", "ϵ"),
    ("varepsilon", "ε"),
    ("zeta", "ζ"),
    ("eta", "η"),
    ("theta", "θ"),
    ("vartheta", "ϑ"),
    ("iota", "ι"),
    ("kappa", "κ"),
    ("lambda", "λ"),
    ("mu", "μ"),
    ("nu", "ν"),
    ("xi", "ξ"),
    ("omicron", "ο"),
    ("pi", "π"),
    ("varpi", "ϖ"),
    ("rho", "ρ"),
    ("varrho", "ϱ"),
    ("sigma", "σ"),
    ("varsigma", "ς"),
    ("tau", "τ"),
    ("upsilon", "υ"),
    ("phi", "ϕ"),
    ("varphi", "φ"),
    ("chi", "χ"),
    ("psi", "ψ"),
    ("omega", "ω"),
    ("Gamma", "Γ"),
    ("Delta", "Δ"),
    ("Theta", "Θ"),
    ("Lambda", "Λ"),
    ("Xi", "Ξ"),
    ("Pi", "Π"),
    ("Sigma", "Σ"),
    ("Upsilon", "Υ"),
    ("Phi", "Φ"),
    ("Psi", "Ψ"),
    ("Omega", "Ω"),
    ("le", "≤"),     // debris-exempt
    ("leq", "≤"),    // debris-exempt
    ("ge", "≥"),     // debris-exempt
    ("geq", "≥"),    // debris-exempt
    ("ne", "≠"),     // debris-exempt
    ("neq", "≠"),    // debris-exempt
    ("approx", "≈"), // debris-exempt
    ("lt", "<"),
    ("gt", ">"),
    ("ll", "≪"), // debris-exempt
    ("gg", "≫"), // debris-exempt
    ("equiv", "≡"),
    ("sim", "∼"),
    ("simeq", "≃"),
    ("cong", "≅"),
    ("propto", "∝"),
    ("infty", "∞"),
    ("cdot", "·"),
    ("times", "×"), // debris-exempt
    ("div", "÷"),
    ("pm", "±"),
    ("mp", "∓"),
    ("ast", "∗"),
    ("star", "⋆"),
    ("circ", "∘"),
    ("bullet", "∙"),
    ("oplus", "⊕"),
    ("otimes", "⊗"),
    ("degree", "°"),
    ("to", "→"),             // debris-exempt
    ("rightarrow", "→"),     // debris-exempt
    ("leftarrow", "←"),      // debris-exempt
    ("gets", "←"),           // debris-exempt
    ("leftrightarrow", "↔"), // debris-exempt
    ("Rightarrow", "⇒"),     // debris-exempt
    ("implies", "⇒"),        // debris-exempt
    ("Leftarrow", "⇐"),      // debris-exempt
    ("Leftrightarrow", "⇔"), // debris-exempt
    ("iff", "⇔"),            // debris-exempt
    ("mapsto", "↦"),         // debris-exempt
    ("uparrow", "↑"),        // debris-exempt
    ("downarrow", "↓"),      // debris-exempt
    ("in", "∈"),
    ("notin", "∉"),
    ("ni", "∋"),
    ("subset", "⊂"),
    ("subseteq", "⊆"),
    ("supset", "⊃"),
    ("supseteq", "⊇"),
    ("cup", "∪"),
    ("cap", "∩"),
    ("setminus", "∖"),
    ("emptyset", "∅"),
    ("varnothing", "∅"),
    ("forall", "∀"),
    ("exists", "∃"),
    ("nexists", "∄"),
    ("neg", "¬"),
    ("lnot", "¬"),
    ("land", "∧"),
    ("wedge", "∧"),
    ("lor", "∨"),
    ("vee", "∨"),
    ("partial", "∂"),
    ("nabla", "∇"),
    ("sum", "∑"),
    ("prod", "∏"),
    ("coprod", "∐"),
    ("int", "∫"),
    ("iint", "∬"),
    ("iiint", "∭"),
    ("oint", "∮"),
    ("ldots", "…"), // debris-exempt
    ("dots", "…"),  // debris-exempt
    ("cdots", "⋯"),
    ("vdots", "⋮"),
    ("ddots", "⋱"),
    ("prime", "′"),
    ("angle", "∠"),
    ("perp", "⊥"),
    ("parallel", "∥"),
    ("mid", "|"),
    ("vert", "|"),
    ("Vert", "‖"),
    ("hbar", "ℏ"),
    ("ell", "ℓ"),
    ("Re", "ℜ"),
    ("Im", "ℑ"),
    ("aleph", "ℵ"),
    ("langle", "⟨"),
    ("rangle", "⟩"),
    ("lfloor", "⌊"),
    ("rfloor", "⌋"),
    ("lceil", "⌈"),
    ("rceil", "⌉"),
    ("lbrace", "{"),
    ("rbrace", "}"),
    ("colon", ":"),
    ("quad", " "),
    ("qquad", "  "),
    ("sin", "sin"),
    ("cos", "cos"),
    ("tan", "tan"),
    ("cot", "cot"),
    ("sec", "sec"),
    ("csc", "csc"),
    ("arcsin", "arcsin"),
    ("arccos", "arccos"),
    ("arctan", "arctan"),
    ("sinh", "sinh"),
    ("cosh", "cosh"),
    ("tanh", "tanh"),
    ("log", "log"),
    ("ln", "ln"),
    ("lg", "lg"),
    ("exp", "exp"),
    ("lim", "lim"),
    ("max", "max"),
    ("min", "min"),
    ("sup", "sup"),
    ("inf", "inf"),
    ("det", "det"),
    ("gcd", "gcd"),
    ("arg", "arg"),
    ("deg", "deg"),
    ("dim", "dim"),
    ("ker", "ker"),
    ("Pr", "Pr"),
    ("bmod", "mod"),
    ("big", ""),
    ("Big", ""),
    ("bigg", ""),
    ("Bigg", ""),
    ("bigl", ""),
    ("bigr", ""),
    ("Bigl", ""),
    ("Bigr", ""),
];

/// Characters with a superscript form.
const SUPERSCRIPTS: &[(char, char)] = &[
    ('0', '⁰'),
    ('1', '¹'),
    ('2', '²'),
    ('3', '³'),
    ('4', '⁴'),
    ('5', '⁵'),
    ('6', '⁶'),
    ('7', '⁷'),
    ('8', '⁸'),
    ('9', '⁹'),
    ('+', '⁺'),
    ('-', '⁻'),
    ('=', '⁼'),
    ('(', '⁽'),
    (')', '⁾'),
    ('a', 'ᵃ'),
    ('b', 'ᵇ'),
    ('c', 'ᶜ'),
    ('d', 'ᵈ'),
    ('e', 'ᵉ'),
    ('f', 'ᶠ'),
    ('g', 'ᵍ'),
    ('h', 'ʰ'),
    ('i', 'ⁱ'),
    ('j', 'ʲ'),
    ('k', 'ᵏ'),
    ('l', 'ˡ'),
    ('m', 'ᵐ'),
    ('n', 'ⁿ'),
    ('o', 'ᵒ'),
    ('p', 'ᵖ'),
    ('r', 'ʳ'),
    ('s', 'ˢ'),
    ('t', 'ᵗ'),
    ('u', 'ᵘ'),
    ('v', 'ᵛ'),
    ('w', 'ʷ'),
    ('x', 'ˣ'),
    ('y', 'ʸ'),
    ('z', 'ᶻ'),
];

/// Characters with a subscript form; far fewer letters have one.
const SUBSCRIPTS: &[(char, char)] = &[
    ('0', '₀'),
    ('1', '₁'),
    ('2', '₂'),
    ('3', '₃'),
    ('4', '₄'),
    ('5', '₅'),
    ('6', '₆'),
    ('7', '₇'),
    ('8', '₈'),
    ('9', '₉'),
    ('+', '₊'),
    ('-', '₋'),
    ('=', '₌'),
    ('(', '₍'),
    (')', '₎'),
    ('a', 'ₐ'),
    ('e', 'ₑ'),
    ('h', 'ₕ'),
    ('i', 'ᵢ'),
    ('j', 'ⱼ'),
    ('k', 'ₖ'),
    ('l', 'ₗ'),
    ('m', 'ₘ'),
    ('n', 'ₙ'),
    ('o', 'ₒ'),
    ('p', 'ₚ'),
    ('r', 'ᵣ'),
    ('s', 'ₛ'),
    ('t', 'ₜ'),
    ('u', 'ᵤ'),
    ('v', 'ᵥ'),
    ('x', 'ₓ'),
];

/// Characters that keep a fraction or root apart from what is on either
/// side of it: operators, relations and arrows.
const OPERATORS: &str = "+-=<>,;:≡∼≃≅∝·÷±∓∗⋆∘∙⊕⊗∈∉∋⊂⊆⊃⊇∪∩∖∧∨¬≤≥≠≈≪≫×→←↔⇒⇐⇔↦↑↓"; // debris-exempt

/// The one operator that does not keep a fraction apart: it binds as
/// tightly as the slash the fraction is written with.
const DIVISION: char = '÷'; // debris-exempt

/// Delimiters that keep a fraction or root apart from what comes before
/// it, and after it.
const OPENING: &str = "([{⟨⌊⌈|‖";
const CLOSING: &str = ")]}⟩⌋⌉|‖";

/// `tex` written out on one line, or None when it holds a command this
/// does not know or does not parse. A run of whitespace is one space, as
/// the formula is read in a sentence. Callers hold `tex` to
/// [`super::math_render`]'s caps first; this only bounds its own
/// recursion.
pub(crate) fn to_unicode(tex: &str) -> Option<String> {
    let mut parser = Parser {
        chars: tex.chars().peekable(),
        depth: 0,
    };
    let line = parser.sequence(false)?.text;
    let line = line.trim();
    (!line.is_empty() && !line.contains(['\\', '\n'])).then(|| line.to_string())
}

/// Written-out text, and whether it starts or ends with a fraction or
/// root, which reads as part of an atom right beside it unless it is put
/// in parentheses.
struct Piece {
    text: String,
    head: Edge,
    tail: Edge,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Fraction,
    Root,
}

/// The fraction or root at one end of a piece, `len` bytes of its text.
#[derive(Clone, Copy)]
struct Edge {
    kind: Kind,
    len: usize,
}

impl Edge {
    const PLAIN: Self = Self {
        kind: Kind::Plain,
        len: 0,
    };
}

impl Piece {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            head: Edge::PLAIN,
            tail: Edge::PLAIN,
        }
    }

    fn compound(text: String, kind: Kind) -> Self {
        let edge = Edge {
            kind,
            len: text.len(),
        };
        Self {
            text,
            head: edge,
            tail: edge,
        }
    }

    /// Whether the whole piece is one fraction or root.
    fn is_compound(&self) -> bool {
        self.head.kind != Kind::Plain && self.head.len == self.text.len()
    }

    /// `pieces` in a row, each fraction or root in parentheses when an
    /// atom is right beside it. A row of just one fraction or root is
    /// one itself, so a group around it is grouped against its own
    /// neighbours, and one the row starts or ends with unparenthesised
    /// is its head or tail, parenthesised when the row's own neighbour
    /// crowds it. A fraction is also parenthesised when `DIVISION` is the
    /// nearest character on a side past any spaces, as spaced TeX puts
    /// each space in a piece of its own.
    fn joined(pieces: Vec<Piece>) -> Self {
        let filled: Vec<Piece> = pieces.into_iter().filter(|p| !p.text.is_empty()).collect();
        let mut solid = filled.iter().filter(|p| !p.text.trim().is_empty());
        if let (Some(only), None) = (solid.next(), solid.next())
            && only.is_compound()
        {
            return Self::compound(only.text.clone(), only.head.kind);
        }
        let mut text = String::new();
        let mut head = Edge::PLAIN;
        let mut tail = Edge::PLAIN;
        for (at, piece) in filled.iter().enumerate() {
            let fraction_head = piece.head.kind == Kind::Fraction;
            let fraction_tail = piece.tail.kind == Kind::Fraction;
            let left = at.checked_sub(1).is_some_and(|before| {
                filled[before]
                    .text
                    .chars()
                    .next_back()
                    .is_some_and(|c| !separates(c, OPENING))
            }) || fraction_head && divides_before(&filled[..at]);
            let right = filled.get(at + 1).is_some_and(|after| {
                after
                    .text
                    .chars()
                    .next()
                    .is_some_and(|c| !separates(c, CLOSING))
            }) || fraction_tail && divides_after(&filled[at + 1..]);
            let whole = piece.is_compound();
            let wrap_head = piece.head.kind != Kind::Plain && (left || whole && right);
            let wrap_tail = !whole && piece.tail.kind != Kind::Plain && right;
            let tail_len = if whole { 0 } else { piece.tail.len };
            let (head_text, rest) = piece.text.split_at(piece.head.len);
            let (middle, tail_text) = rest.split_at(rest.len() - tail_len);
            push_wrapped(&mut text, head_text, wrap_head);
            text.push_str(middle);
            push_wrapped(&mut text, tail_text, wrap_tail);
            if at == 0 && !wrap_head {
                head = piece.head;
            }
            if at + 1 == filled.len() && !(wrap_tail || whole && wrap_head) {
                tail = piece.tail;
            }
        }
        Self { text, head, tail }
    }
}

fn push_wrapped(text: &mut String, part: &str, wrap: bool) {
    if wrap {
        text.push('(');
        text.push_str(part);
        text.push(')');
    } else {
        text.push_str(part);
    }
}

/// Whether `c` beside a fraction or root keeps it apart: whitespace, an
/// operator, or one of `delimiters`, the ones that face it.
fn separates(c: char, delimiters: &str) -> bool {
    c.is_whitespace() || OPERATORS.contains(c) || delimiters.contains(c)
}

/// Whether the last non-space character of `pieces` is `DIVISION`.
fn divides_before(pieces: &[Piece]) -> bool {
    nearest_solid(pieces.iter().rev().flat_map(|p| p.text.chars().rev())) == Some(DIVISION)
}

/// Whether the first non-space character of `pieces` is `DIVISION`.
fn divides_after(pieces: &[Piece]) -> bool {
    nearest_solid(pieces.iter().flat_map(|p| p.text.chars())) == Some(DIVISION)
}

fn nearest_solid(mut chars: impl Iterator<Item = char>) -> Option<char> {
    chars.find(|c| !c.is_whitespace())
}

struct Parser<'a> {
    chars: Peekable<Chars<'a>>,
    depth: usize,
}

impl Parser<'_> {
    /// The tokens up to the end of the formula, or up to and past the `}`
    /// that closes the group when `in_group`.
    fn sequence(&mut self, in_group: bool) -> Option<Piece> {
        let mut pieces: Vec<Piece> = Vec::new();
        loop {
            match self.chars.peek().copied() {
                None if in_group => return None,
                None => break,
                Some('}') => {
                    self.chars.next();
                    if !in_group {
                        return None;
                    }
                    break;
                }
                Some(c) if c.is_whitespace() => {
                    self.skip_whitespace();
                    let spaced = pieces
                        .iter()
                        .rev()
                        .find(|p| !p.text.is_empty())
                        .is_some_and(|p| p.text.ends_with(' '));
                    if !spaced {
                        pieces.push(Piece::plain(" "));
                    }
                }
                Some(script @ ('^' | '_')) => {
                    self.chars.next();
                    let map = if script == '^' {
                        SUPERSCRIPTS
                    } else {
                        SUBSCRIPTS
                    };
                    let argument = self.script_argument()?;
                    pieces.push(Piece::plain(scripted(script, &argument.text, map)));
                }
                Some(_) => pieces.push(self.atom()?),
            }
        }
        Some(Piece::joined(pieces))
    }

    /// One group, command or character.
    fn atom(&mut self) -> Option<Piece> {
        match self.chars.next()? {
            '{' => self.nested(|parser| parser.sequence(true)),
            '\\' => self.nested(Self::command),
            '}' | '^' | '_' | '&' | '#' | '%' => None,
            '~' => Some(Piece::plain(" ")),
            c if c.is_control() => None,
            c => Some(Piece::plain(c)),
        }
    }

    /// What `read` gives one level deeper, or None past the deepest the
    /// caps let braces nest. Font commands nest without braces, so the
    /// caps alone do not bound how deep this recurses.
    fn nested(&mut self, read: impl FnOnce(&mut Self) -> Option<Piece>) -> Option<Piece> {
        if self.depth >= MAX_NESTING {
            return None;
        }
        self.depth += 1;
        let piece = read(self);
        self.depth -= 1;
        piece
    }

    /// What a script applies to: the atom right after it. A blank there
    /// is refused, as `_` before a space is more often prose than TeX.
    fn script_argument(&mut self) -> Option<Piece> {
        if self.chars.peek().is_none_or(|c| c.is_whitespace()) {
            return None;
        }
        self.atom()
    }

    /// A command's argument, which TeX lets whitespace come before.
    fn argument(&mut self) -> Option<Piece> {
        self.skip_whitespace();
        self.atom()
    }

    fn skip_whitespace(&mut self) {
        while self.chars.next_if(|c| c.is_whitespace()).is_some() {}
    }

    /// The command after a backslash, with its arguments.
    fn command(&mut self) -> Option<Piece> {
        let mut name = String::new();
        while let Some(letter) = self.chars.next_if(char::is_ascii_alphabetic) {
            name.push(letter);
        }
        if name.is_empty() {
            return match self.chars.next()? {
                ',' | ':' | ';' | ' ' => Some(Piece::plain(" ")),
                '!' => Some(Piece::plain("")),
                '|' => Some(Piece::plain("‖")),
                c @ ('{' | '}' | '_' | '%' | '$' | '&' | '#') => Some(Piece::plain(c)),
                _ => None,
            };
        }
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                let over = self.argument()?.text;
                let under = self.argument()?.text;
                Some(Piece::compound(
                    format!(
                        "{}/{}",
                        parenthesised(&over, char::is_alphanumeric),
                        parenthesised(&under, |c| c.is_ascii_digit())
                    ),
                    Kind::Fraction,
                ))
            }
            "sqrt" => {
                self.skip_whitespace();
                if self.chars.peek() == Some(&'[') {
                    return None;
                }
                let argument = self.argument()?.text;
                Some(Piece::compound(
                    format!("√{}", parenthesised(&argument, |c| c.is_ascii_digit())),
                    Kind::Root,
                ))
            }
            "text" => self.text().map(Piece::plain),
            "mathrm" | "mathbf" | "mathit" | "operatorname" => self.argument(),
            "left" | "right" => {
                self.skip_whitespace();
                self.chars.next_if_eq(&'.');
                Some(Piece::plain(""))
            }
            name => SYMBOLS
                .iter()
                .find(|(command, _)| *command == name)
                .map(|(_, text)| Piece::plain(*text)),
        }
    }

    /// The braced argument of `\text` as written, its inner braces
    /// dropped. It is read as prose, so a command or `$` in it is refused
    /// rather than drawn as math.
    fn text(&mut self) -> Option<String> {
        self.skip_whitespace();
        self.chars.next_if_eq(&'{')?;
        let mut depth = 0;
        let mut out = String::new();
        loop {
            match self.chars.next()? {
                '{' => depth += 1,
                '}' if depth == 0 => return Some(out),
                '}' => depth -= 1,
                '\\' | '$' => return None,
                c if c.is_whitespace() => out.push(' '),
                c if c.is_control() => return None,
                c => out.push(c),
            }
        }
    }
}

/// `part` in parentheses when it is more than one character and not all
/// of them may stand bare, so `a+b` over `c` reads `(a+b)/c` rather than
/// `a+b/c`. A numerator of letters and numbers stays bare (`ab/c`), but a
/// denominator or a root's argument only as a number (`1/(2x)`, `√12`).
fn parenthesised(part: &str, bare: impl Fn(char) -> bool) -> String {
    let compound = part.chars().count() > 1 && !part.chars().all(bare);
    if compound {
        format!("({part})")
    } else {
        part.to_string()
    }
}

/// `argument` as a script: in small characters when every character of
/// it has one in `map`, else after `marker`, in parentheses unless it is a
/// single character.
fn scripted(marker: char, argument: &str, map: &[(char, char)]) -> String {
    let compact: String = argument.chars().filter(|c| !c.is_whitespace()).collect();
    let small: Option<String> = compact
        .chars()
        .map(|c| map.iter().find(|(from, _)| *from == c).map(|(_, to)| *to))
        .collect();
    match small {
        Some(small) => small,
        None if compact.chars().count() == 1 => format!("{marker}{compact}"),
        None => format!("{marker}({})", argument.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::rich::math_render::MAX_TEX_BYTES;

    #[test]
    fn the_common_formulas_are_written_out() {
        for (tex, line) in [
            ("x^2", "x²"),
            ("a_i", "aᵢ"),
            ("\\frac{1}{2}", "1/2"),
            ("\\sqrt{2}", "√2"),
            ("\\alpha+\\beta", "α+β"),
            ("\\sum_{i=1}^n x_i", "∑ᵢ₌₁ⁿ xᵢ"),
            ("e^{i\\pi}+1=0", "e^(iπ)+1=0"),
            ("\\frac{a+b}{c}", "(a+b)/c"),
            ("x^{n+1}", "xⁿ⁺¹"),
            ("a_{ij}", "aᵢⱼ"),
            ("e^{-x}", "e⁻ˣ"),
            ("x^2 + y^2", "x² + y²"),
            ("\\pi r^2", "π r²"),
        ] {
            assert_eq!(to_unicode(tex).as_deref(), Some(line), "{tex}");
        }
    }

    #[test]
    fn an_unknown_command_is_not_written_out() {
        for tex in [
            "\\foo{x}",
            "a + \\unknowncommand",
            "\\mathbb{R}",
            "\\begin{pmatrix} a \\end{pmatrix}",
        ] {
            assert_eq!(to_unicode(tex), None, "{tex}");
        }
    }

    /// A script uses small characters only when each of its characters
    /// has one; a single character without one goes after the marker, and
    /// more go in parentheses.
    #[test]
    fn a_script_without_small_characters_is_written_with_its_marker() {
        for (tex, line) in [
            ("x^n", "xⁿ"),
            ("x^{n + 1}", "xⁿ⁺¹"),
            ("e^\\pi", "e^π"),
            ("a_b", "a_b"),
            ("a_{bc}", "a_(bc)"),
            ("x^{q+1}", "x^(q+1)"),
            ("x^{2^3}", "x^(2³)"),
            ("x^{}", "x"),
            ("\\int_0^1 x^2\\,dx", "∫₀¹ x² dx"),
        ] {
            assert_eq!(to_unicode(tex).as_deref(), Some(line), "{tex}");
        }
    }

    /// A numerator is in parentheses unless it is letters and numbers, a
    /// denominator and a root's argument unless they are one character
    /// or a number. A fraction or root is in parentheses when an atom is
    /// right beside it, but not beside a space, an operator or a
    /// delimiter that faces it.
    #[test]
    fn compound_parts_are_parenthesised() {
        for (tex, line) in [
            ("\\frac{12}{n}", "12/n"),
            ("\\frac{ab}{c}", "ab/c"),
            ("\\frac{1}{12}", "1/12"),
            ("\\frac 1 2", "1/2"),
            ("\\frac12", "1/2"),
            ("\\frac{1}{x+1}", "1/(x+1)"),
            ("\\frac{1}{2x}", "1/(2x)"),
            ("\\frac{v}{2m}", "v/(2m)"),
            ("\\frac{\\alpha}{2}", "α/2"),
            ("\\sqrt{x^2+1}", "√(x²+1)"),
            ("\\sqrt x", "√x"),
            ("\\sqrt{2x}", "√(2x)"),
            ("\\frac{\\sqrt{2}}{2}", "(√2)/2"),
            ("\\frac{\\frac{a}{b}}{c}", "(a/b)/c"),
            ("\\frac{1}{2}mv^2", "(1/2)mv²"),
            ("2\\frac{1}{2}", "2(1/2)"),
            ("\\frac{a}{b}\\frac{c}{d}", "(a/b)(c/d)"),
            ("\\sqrt{2}x", "(√2)x"),
            ("\\frac{a}{b}^2", "(a/b)²"),
            ("{\\frac12}x", "(1/2)x"),
            ("\\mathrm{\\frac12}x", "(1/2)x"),
            ("{x \\frac{a}{b}}y", "x (a/b)y"),
            ("x{\\frac{a}{b} y}", "x(a/b) y"),
            ("1/\\frac{a}{b}", "1/(a/b)"),
            ("(x)\\frac{a}{b}", "(x)(a/b)"),
            ("\\frac{a}{b}(x)", "(a/b)(x)"),
            ("x = \\frac{a}{b} + 1", "x = a/b + 1"),
            ("a\\le\\frac{1}{2}", "a≤1/2"),          // debris-exempt
            ("a\\div\\frac{1}{2}", "a÷(1/2)"),       // debris-exempt
            ("\\frac{1}{2}\\div a", "(1/2)÷ a"),     // debris-exempt
            ("a \\div \\frac{1}{2}", "a ÷ (1/2)"),   // debris-exempt
            ("\\frac{1}{2} \\div a", "(1/2) ÷ a"),   // debris-exempt
            ("a \\div b \\frac{1}{2}", "a ÷ b 1/2"), // debris-exempt
            ("a\\div\\sqrt{2}", "a÷√2"),             // debris-exempt
            ("\\frac{1}{2}\\,x", "1/2 x"),
            ("\\left(\\frac{a}{b}\\right)", "(a/b)"),
            ("|\\frac{a}{b}|", "|a/b|"),
        ] {
            assert_eq!(to_unicode(tex).as_deref(), Some(line), "{tex}");
        }
    }

    #[test]
    fn symbols_spacing_and_fonts_are_written_out() {
        for (tex, line) in [
            ("a \\le b", "a ≤ b"),                 // debris-exempt
            ("x \\to \\infty", "x → ∞"),           // debris-exempt
            ("a \\cdot b \\times c", "a · b × c"), // debris-exempt
            ("\\Delta \\Omega", "Δ Ω"),
            ("\\text{if } x \\in A", "if x ∈ A"),
            ("\\mathrm{d}x", "dx"),
            ("\\mathbf{v}", "v"),
            ("\\operatorname{sgn} x", "sgn x"),
            ("\\left. x \\right|", "x |"),
            ("\\{ a \\}", "{ a }"),
            ("a\\qquad b", "a  b"),
            ("x\n\t+  y", "x + y"),
            ("\\sin x", "sin x"),
        ] {
            assert_eq!(to_unicode(tex).as_deref(), Some(line), "{tex}");
        }
    }

    /// Whatever cannot be written out on one line, or is not TeX this
    /// reads, gives None.
    #[test]
    fn malformed_or_unsupported_tex_is_not_written_out() {
        for tex in [
            "",
            "   ",
            "\\left.\\right.",
            "\\sqrt[3]{x}",
            "\\sqrt [3]{x}",
            "\\frac{1}{2",
            "x}",
            "a \\\\ b",
            "a & b",
            "x^",
            "x_ y",
            "_d_",
            "x^^2",
            "\\text{a \\alpha}",
            "\\text{unclosed",
            "a\u{1b}b",
            "\\",
        ] {
            assert_eq!(to_unicode(tex), None, "{tex:?}");
        }
    }

    /// No line holds a backslash or a newline, whatever the input.
    #[test]
    fn a_line_never_holds_a_backslash_or_newline() {
        for tex in ["\\backslash", "\\text{a\nb}", "\\{\\}", "a\\ b"] {
            if let Some(line) = to_unicode(tex) {
                assert!(!line.contains(['\\', '\n']), "{tex:?}: {line:?}");
            }
        }
    }

    /// Font commands nest without braces, which the caps do not count, so
    /// the parser stops past the deepest braces may nest rather than
    /// overflow its stack.
    #[test]
    fn a_chain_of_font_commands_deeper_than_the_nesting_cap_is_refused() {
        let chain = format!("{}x", "\\mathrm".repeat(MAX_TEX_BYTES / 7));
        assert_eq!(to_unicode(&chain), None);
        let deepest = format!("{}x", "\\mathrm ".repeat(MAX_NESTING));
        assert_eq!(to_unicode(&deepest).as_deref(), Some("x"));
        let deeper = format!("{}x", "\\mathrm ".repeat(MAX_NESTING + 1));
        assert_eq!(to_unicode(&deeper), None);
    }
}
