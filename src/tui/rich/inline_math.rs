//! Inline LaTeX written out on one line of Unicode: Greek letters and
//! symbols as their characters, scripts as superscript or subscript
//! characters, fractions as `a/b` and roots after a radical sign. A
//! formula with a command this does not know is not written out at all,
//! so the caller can draw it another way or show its source.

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

/// `tex` written out on one line, or None when it holds a command this
/// does not know or does not parse. A run of whitespace is one space, as
/// the formula is read in a sentence.
pub(crate) fn to_unicode(tex: &str) -> Option<String> {
    let mut parser = Parser {
        chars: tex.chars().peekable(),
    };
    let line = parser.sequence(false)?;
    let line = line.trim();
    (!line.is_empty() && !line.contains(['\\', '\n'])).then(|| line.to_string())
}

struct Parser<'a> {
    chars: Peekable<Chars<'a>>,
}

impl Parser<'_> {
    /// The tokens up to the end of the formula, or up to and past the `}`
    /// that closes the group when `in_group`.
    fn sequence(&mut self, in_group: bool) -> Option<String> {
        let mut out = String::new();
        loop {
            match self.chars.peek().copied() {
                None => return (!in_group).then_some(out),
                Some('}') => {
                    self.chars.next();
                    return in_group.then_some(out);
                }
                Some(c) if c.is_whitespace() => {
                    self.skip_whitespace();
                    if !out.ends_with(' ') {
                        out.push(' ');
                    }
                }
                Some(script @ ('^' | '_')) => {
                    self.chars.next();
                    let map = if script == '^' {
                        SUPERSCRIPTS
                    } else {
                        SUBSCRIPTS
                    };
                    out.push_str(&scripted(script, &self.script_argument()?, map));
                }
                Some(_) => out.push_str(&self.atom()?),
            }
        }
    }

    /// One group, command or character.
    fn atom(&mut self) -> Option<String> {
        match self.chars.next()? {
            '{' => self.sequence(true),
            '\\' => self.command(),
            '}' | '^' | '_' | '&' | '#' | '%' => None,
            '~' => Some(" ".to_string()),
            c if c.is_control() => None,
            c => Some(c.to_string()),
        }
    }

    /// What a script applies to: the atom right after it. A blank there
    /// is refused, as `_` before a space is more often prose than TeX.
    fn script_argument(&mut self) -> Option<String> {
        if self.chars.peek().is_none_or(|c| c.is_whitespace()) {
            return None;
        }
        self.atom()
    }

    /// A command's argument, which TeX lets whitespace come before.
    fn argument(&mut self) -> Option<String> {
        self.skip_whitespace();
        self.atom()
    }

    fn skip_whitespace(&mut self) {
        while self.chars.next_if(|c| c.is_whitespace()).is_some() {}
    }

    /// The command after a backslash, with its arguments.
    fn command(&mut self) -> Option<String> {
        let mut name = String::new();
        while let Some(letter) = self.chars.next_if(char::is_ascii_alphabetic) {
            name.push(letter);
        }
        if name.is_empty() {
            return match self.chars.next()? {
                ',' | ':' | ';' | ' ' => Some(" ".to_string()),
                '!' => Some(String::new()),
                '|' => Some("‖".to_string()),
                c @ ('{' | '}' | '_' | '%' | '$' | '&' | '#') => Some(c.to_string()),
                _ => None,
            };
        }
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                let over = self.argument()?;
                let under = self.argument()?;
                Some(format!(
                    "{}/{}",
                    parenthesised(&over),
                    parenthesised(&under)
                ))
            }
            "sqrt" => {
                self.skip_whitespace();
                if self.chars.peek() == Some(&'[') {
                    return None;
                }
                Some(format!("√{}", parenthesised(&self.argument()?)))
            }
            "text" => self.text(),
            "mathrm" | "mathbf" | "mathit" | "operatorname" => self.argument(),
            "left" | "right" => {
                self.skip_whitespace();
                self.chars.next_if_eq(&'.');
                Some(String::new())
            }
            name => SYMBOLS
                .iter()
                .find(|(command, _)| *command == name)
                .map(|(_, text)| text.to_string()),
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

/// `part` in parentheses when it is more than one letter or number, so
/// `a+b` over `c` reads `(a+b)/c` rather than `a+b/c`.
fn parenthesised(part: &str) -> String {
    let compound = part.chars().count() > 1 && !part.chars().all(char::is_alphanumeric);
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

    /// A fraction's part and a root's argument are in parentheses when
    /// they are more than one letter or number.
    #[test]
    fn compound_parts_are_parenthesised() {
        for (tex, line) in [
            ("\\frac{12}{n}", "12/n"),
            ("\\frac 1 2", "1/2"),
            ("\\frac12", "1/2"),
            ("\\frac{1}{x+1}", "1/(x+1)"),
            ("\\frac{\\alpha}{2}", "α/2"),
            ("\\sqrt{x^2+1}", "√(x²+1)"),
            ("\\sqrt x", "√x"),
            ("\\frac{\\sqrt{2}}{2}", "(√2)/2"),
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
            ("\\left(\\frac{a}{b}\\right)", "(a/b)"),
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

    /// Font commands nest without braces and are not counted by the
    /// caps, so the most of them the size cap lets through must still be
    /// read within a test thread's stack.
    #[test]
    fn the_longest_chain_of_font_commands_is_read() {
        let chain = format!("{}x", "\\mathrm ".repeat(4095 / 8));
        assert_eq!(to_unicode(&chain).as_deref(), Some("x"));
    }
}
