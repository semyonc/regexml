use icu_collections::codepointinvlist::{CodePointInversionList, CodePointInversionListBuilder};

const IS_DISJOINT_CHECK_THRESHOLD: usize = 100;

#[derive(Clone)]
pub(crate) struct CharacterClass {
    list: CodePointInversionList<'static>,
    // bit `c` is set when the ASCII character `c` is in `list`: an index of
    // the list, not more state
    ascii: u128,
}

// What `{:?}` printed before the ASCII index was added: the list alone.
impl std::fmt::Debug for CharacterClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CharacterClass").field(&self.list).finish()
    }
}

fn compute_ascii_mask(list: &CodePointInversionList<'_>) -> u128 {
    let mut mask = 0u128;
    for range in list.iter_ranges() {
        let start = *range.start();
        if start >= 128 {
            break;
        }
        let end = (*range.end()).min(127);
        let width = end - start + 1;
        let bits = if width == 128 {
            u128::MAX
        } else {
            ((1u128 << width) - 1) << start
        };
        mask |= bits;
    }
    mask
}

impl CharacterClass {
    pub(crate) fn new(code_point_inversion_list: CodePointInversionList<'static>) -> Self {
        let ascii = compute_ascii_mask(&code_point_inversion_list);
        Self {
            list: code_point_inversion_list,
            ascii,
        }
    }

    pub(crate) fn as_code_point_inversion_list(&self) -> &CodePointInversionList<'static> {
        &self.list
    }

    #[inline]
    pub(crate) fn ascii_mask(&self) -> u128 {
        self.ascii
    }

    #[inline]
    pub(crate) fn has_non_ascii(&self) -> bool {
        self.list.size() > self.ascii.count_ones() as usize
    }

    pub(crate) fn empty() -> Self {
        let code_point_inversion_list_builder = CodePointInversionListBuilder::new();
        Self {
            list: code_point_inversion_list_builder.build(),
            ascii: 0,
        }
    }

    pub(crate) fn all() -> Self {
        Self {
            list: CodePointInversionList::all(),
            ascii: u128::MAX,
        }
    }

    #[inline]
    pub(crate) fn contains(&self, c: char) -> bool {
        let cp = c as u32;
        if cp < 128 {
            (self.ascii >> cp) & 1 != 0
        } else {
            self.list.contains(c)
        }
    }

    /// Gives a hint whether the character class is disjoint with
    /// another.
    ///
    /// This may not give false positives, but if it's prohibitively
    /// expensive to determine whether they are disjoint, may provide
    /// a false negative. This is okay as it's only used to trigger
    /// optimizations.
    pub(crate) fn is_disjoint(&self, other: &Self) -> bool {
        if (self.ascii & other.ascii) != 0 {
            return false;
        }
        if !self.has_non_ascii() || !other.has_non_ascii() {
            return true;
        }
        // if any character is in both code point inversion lists,
        // then it's not disjoint. This is not as simple as checking
        // whether a range is contained in the other, as the ranges may
        // not fully overlap. We therefore have to go through each character
        // in one and check the other. But if the counter reaches a
        // threshold we give up.
        let mut count = 0;
        for r in other.list.iter_chars() {
            if self.contains(r) {
                return false;
            }
            count += 1;
            if count > IS_DISJOINT_CHECK_THRESHOLD {
                return false;
            }
        }
        true
    }
}

pub(crate) enum CharacterClassBuilder {
    // We could simply use the CodeInversionListBuilder everywhere, but the
    // regex compiler needs single character information, so we handle it
    // separately.

    // Refactoring the regex compiler may allow us to remove this
    // wrinkle
    Char(char),
    CodePointInversionListBuilder(CodePointInversionListBuilder),
}

impl From<CodePointInversionListBuilder> for CharacterClassBuilder {
    fn from(builder: CodePointInversionListBuilder) -> Self {
        Self::CodePointInversionListBuilder(builder)
    }
}

impl CharacterClassBuilder {
    pub(crate) fn from_char(c: char) -> Self {
        CharacterClassBuilder::Char(c)
    }

    pub(crate) fn from_str(s: &str) -> Self {
        let mut builder = CodePointInversionListBuilder::new();
        for c in s.chars() {
            builder.add_char(c);
        }
        Self::CodePointInversionListBuilder(builder)
    }

    pub(crate) fn complement(self) -> Self {
        match self {
            CharacterClassBuilder::Char(c) => {
                let builder = Self::from_char(c);
                builder.complement()
            }

            CharacterClassBuilder::CodePointInversionListBuilder(mut builder) => {
                builder.complement();
                CharacterClassBuilder::CodePointInversionListBuilder(builder)
            }
        }
    }

    pub(crate) fn union(self, other: Self) -> Self {
        match (self, other) {
            (CharacterClassBuilder::Char(a), CharacterClassBuilder::Char(b)) => {
                let mut builder = CodePointInversionListBuilder::new();
                builder.add_char(a);
                builder.add_char(b);
                CharacterClassBuilder::CodePointInversionListBuilder(builder)
            }
            (
                CharacterClassBuilder::Char(a),
                CharacterClassBuilder::CodePointInversionListBuilder(mut b),
            ) => {
                b.add_char(a);
                CharacterClassBuilder::CodePointInversionListBuilder(b)
            }
            (
                CharacterClassBuilder::CodePointInversionListBuilder(b),
                CharacterClassBuilder::Char(a),
            ) => {
                let a = Self::from_char(a);
                a.union(CharacterClassBuilder::CodePointInversionListBuilder(b))
            }
            (
                CharacterClassBuilder::CodePointInversionListBuilder(mut a),
                CharacterClassBuilder::CodePointInversionListBuilder(b),
            ) => {
                a.add_set(&b.build());
                CharacterClassBuilder::CodePointInversionListBuilder(a)
            }
        }
    }

    pub(crate) fn difference(self, other: Self) -> Self {
        match (self, other) {
            (CharacterClassBuilder::Char(a), CharacterClassBuilder::Char(b)) => {
                if a == b {
                    CharacterClassBuilder::from_str("")
                } else {
                    CharacterClassBuilder::from_char(a)
                }
            }
            (
                CharacterClassBuilder::Char(a),
                CharacterClassBuilder::CodePointInversionListBuilder(b),
            ) => {
                let mut builder = CodePointInversionListBuilder::new();
                builder.add_char(a);
                builder.remove_set(&b.build());
                CharacterClassBuilder::CodePointInversionListBuilder(builder)
            }
            (
                CharacterClassBuilder::CodePointInversionListBuilder(mut a),
                CharacterClassBuilder::Char(b),
            ) => {
                a.remove_char(b);
                CharacterClassBuilder::CodePointInversionListBuilder(a)
            }
            (
                CharacterClassBuilder::CodePointInversionListBuilder(mut a),
                CharacterClassBuilder::CodePointInversionListBuilder(b),
            ) => {
                a.remove_set(&b.build());
                CharacterClassBuilder::CodePointInversionListBuilder(a)
            }
        }
    }

    pub(crate) fn build(self) -> CharacterClass {
        match self {
            CharacterClassBuilder::Char(c) => CharacterClassBuilder::from_char(c).build(),
            CharacterClassBuilder::CodePointInversionListBuilder(builder) => {
                CharacterClass::new(builder.build())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(ranges: &[(u32, u32)]) -> CharacterClass {
        let mut builder = CodePointInversionListBuilder::new();
        for &(start, end) in ranges {
            builder.add_range32(start..=end);
        }
        CharacterClass::new(builder.build())
    }

    /// Whether two classes share a character, by going through the ranges of
    /// one and asking the list of the other.
    fn share_a_character(a: &CharacterClass, b: &CharacterClass) -> bool {
        a.as_code_point_inversion_list().iter_ranges().any(|range| {
            b.as_code_point_inversion_list()
                .iter_ranges()
                .any(|other| *range.start() <= *other.end() && *other.start() <= *range.end())
        })
    }

    fn samples() -> Vec<CharacterClass> {
        vec![
            CharacterClass::empty(),
            CharacterClass::all(),
            class(&[(0, 0)]),
            class(&[(0, 127)]),
            class(&[(0, 128)]),
            class(&[(127, 127)]),
            class(&[(127, 128)]),
            class(&[(128, 128)]),
            class(&[(0x30, 0x39)]),
            class(&[(0x41, 0x5A), (0x61, 0x7A)]),
            class(&[(0x41, 0x5A), (0x61, 0x7A), (0xC0, 0x24F)]),
            class(&[(0x21, 0xFF)]),
            class(&[(0x7E, 0x81)]),
            class(&[(0x100, 0x2FF)]),
            class(&[(0x200, 0x10FFFF)]),
            class(&[(0x1D538, 0x1D53B)]),
            class(&[(0x30, 0x39), (0x660, 0x669)]),
            CharacterClassBuilder::from_str("b").complement().build(),
            CharacterClassBuilder::from_str("abc1").build(),
        ]
    }

    #[test]
    fn the_ascii_index_agrees_with_the_list() {
        for class in samples() {
            let list = class.as_code_point_inversion_list();
            for cp in 0..128u32 {
                let c = char::from_u32(cp).unwrap();
                assert_eq!(class.contains(c), list.contains(c), "{class:?} {cp}");
                assert_eq!(
                    (class.ascii_mask() >> cp) & 1 != 0,
                    list.contains(c),
                    "{class:?} {cp}"
                );
            }
            for c in [
                '\u{80}',
                '\u{FF}',
                '\u{100}',
                '\u{2FF}',
                '\u{1D538}',
                '\u{10FFFF}',
            ] {
                assert_eq!(class.contains(c), list.contains(c), "{class:?} {c:?}");
            }
            assert_eq!(
                class.has_non_ascii(),
                list.iter_ranges().any(|range| *range.end() >= 128),
                "{class:?}"
            );
        }
    }

    #[test]
    fn disjoint_is_never_said_of_classes_that_share_a_character() {
        let samples = samples();
        for a in &samples {
            for b in &samples {
                if a.is_disjoint(b) {
                    assert!(!share_a_character(a, b), "{a:?} and {b:?}");
                }
            }
        }
    }

    #[test]
    fn disjoint_is_seen_from_the_ascii_index() {
        let digits = class(&[(0x30, 0x39)]);
        let letters = class(&[(0x41, 0x5A), (0x61, 0x7A), (0xC0, 0x24F)]);
        let not_b = CharacterClassBuilder::from_str("b").complement().build();
        // A class of ASCII characters only and a class with none of them: no
        // character of the large class has to be looked at, in either order.
        assert!(digits.is_disjoint(&letters));
        assert!(letters.is_disjoint(&digits));
        assert!(class(&[(0x62, 0x62)]).is_disjoint(&not_b));
        assert!(not_b.is_disjoint(&class(&[(0x62, 0x62)])));
        assert!(digits.is_disjoint(&class(&[(0x100, 0x10FFFF)])));
        // A shared ASCII character settles it the other way at once.
        assert!(!digits.is_disjoint(&class(&[(0x39, 0x10FFFF)])));
        assert!(!class(&[(0x61, 0x61)]).is_disjoint(&not_b));
        // Two classes with characters beyond ASCII are compared as before:
        // through the characters of the second, and past a hundred of them
        // the answer is "not disjoint", which misses an optimization and is
        // never wrong.
        assert!(class(&[(0x100, 0x110)]).is_disjoint(&class(&[(0x200, 0x210)])));
        assert!(!class(&[(0x100, 0x110)]).is_disjoint(&class(&[(0x110, 0x210)])));
        assert!(!class(&[(0x100, 0x110)]).is_disjoint(&class(&[(0x1000, 0x2000)])));
    }
}
