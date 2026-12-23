//! Compiled character-class DFA for fast, allocation-free `is_full_match` and
//! `is_match` across haystacks of any length.
//!
//! # Architecture
//!
//! When only a boolean verdict is needed and the expression has no
//! back-references, no interior `^`/`$` anchors (and no multiline anchors), and
//! no case-insensitive literal atoms, the expression is compiled lazily on
//! first use into a deterministic finite automaton over character equivalence
//! classes:
//!
//! 1. **Glushkov NFA (position automaton):** Each character-consuming leaf
//!    (`Atom` character or `CharClass`) becomes a position `0..P` (`P <= 255`),
//!    with bounded repetitions unrolled within a strict position budget. There
//!    are no epsilon transitions; a bitset of up to 256 bits (`[u64; 4]`) holds
//!    both active positions and the synthetic accepting sentinel bit `P`.
//! 2. **Unicode equivalence-class compression:** All 128 ASCII bytes are
//!    partitioned via bit-parallel `u128` mask refinement. Non-ASCII code
//!    points (`U+0080..=U+10FFFF`) are partitioned via an endpoint sweep over
//!    the predicates that match non-ASCII characters, merging any non-ASCII
//!    signature that matches the exact same NFA positions as an ASCII class.
//!    This avoids UTF-8 multi-byte state explosion for Unicode categories like
//!    `\p{L}` or `[!-\u{FF}]`.
//! 3. **Bounded subset construction:** States are capped at `MAX_DFA_STATES`
//!    and transition entries at `MAX_TRANSITIONS`, so state offsets fit in `u16`
//!    pre-multiplied by the class stride. State `0` is always the self-looping
//!    dead state, and all accepting states are grouped at the end so
//!    acceptance is a single comparison (`state >= first_accept`).
//! 4. **Zero-allocation execution:** ASCII haystacks (and ASCII prefixes/chunks
//!    of UTF-8 haystacks) advance directly over `haystack.as_bytes()` without
//!    decoding UTF-8 or copying to a `Vec<char>` / `[char; 127]`. A search
//!    that is not anchored at the start passes over a chunk of sixteen bytes
//!    without stepping when it is in its start state and none of them leaves
//!    it (`Dfa::stays_in_start`).
//!
//! Patterns exceeding the NFA/DFA budgets (for example `(a?){5000}` or
//! exponential DFA families like `.*a.{20}`) return `None` once and fall back
//! to `position_sets` / `ReMatcher`.

use ahash::{HashMap, HashMapExt};

use crate::character_class::CharacterClass;
use crate::operation::Operation;
use crate::re_program::{ReProgram, OPT_HASBACKREFS};

/// Maximum number of Glushkov positions (bit `MAX_POSITIONS` is the synthetic
/// accepting sentinel, fitting in `[u64; 4]`).
const MAX_POSITIONS: usize = 255;

/// Maximum number of distinct character equivalence classes (indices `0..255`
/// fit in `u8`).
const MAX_CLASSES: usize = 255;

/// Maximum number of DFA states per compiled automaton.
const MAX_DFA_STATES: usize = 1024;

/// Maximum number of `u16` transition table entries (`64 KiB` cap; every
/// pre-multiplied state offset fits in `u16` since `MAX_TRANSITIONS < 65536`).
const MAX_TRANSITIONS: usize = 32_768;

/// Maximum number of distinct non-ASCII predicates tracked in the `u64` sweep.
const MAX_NON_ASCII_PREDS: usize = 64;

/// Maximum number of endpoint events accepted during non-ASCII range sweep.
const MAX_RANGE_EVENTS: usize = 16_384;

/// A compact 256-bit set for Glushkov NFA positions + accepting sentinel bit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
struct Bits([u64; 4]);

impl Bits {
    const EMPTY: Self = Self([0; 4]);

    #[inline]
    fn set(&mut self, bit: usize) {
        self.0[bit >> 6] |= 1u64 << (bit & 63);
    }

    #[inline]
    fn contains(&self, bit: usize) -> bool {
        (self.0[bit >> 6] >> (bit & 63)) & 1 != 0
    }

    #[inline]
    fn or_assign(&mut self, other: &Self, words: usize) {
        for w in 0..words {
            self.0[w] |= other.0[w];
        }
    }

    #[inline]
    fn union(&self, other: &Self, words: usize) -> Self {
        let mut out = *self;
        out.or_assign(other, words);
        out
    }

    #[inline]
    fn and(&self, other: &Self, words: usize) -> Self {
        let mut out = Self::EMPTY;
        for w in 0..words {
            out.0[w] = self.0[w] & other.0[w];
        }
        out
    }

    #[inline]
    fn is_empty(&self, words: usize) -> bool {
        let mut acc = 0u64;
        for w in 0..words {
            acc |= self.0[w];
        }
        acc == 0
    }

    #[inline]
    fn for_each(&self, words: usize, mut f: impl FnMut(usize)) {
        for w in 0..words {
            let mut word = self.0[w];
            let base = w << 6;
            while word != 0 {
                f(base + word.trailing_zeros() as usize);
                word &= word - 1;
            }
        }
    }
}

/// How non-ASCII characters (`U+0080..=U+10FFFF`) map to an equivalence class.
#[derive(Debug)]
enum NonAsciiMap {
    /// Every non-ASCII code point maps to the same class.
    AllSame(u8),
    /// Code points `< split` map to `below`; `>= split` map to `at_or_above`.
    /// Covers common Latin-1 patterns like `[!-\u{FF}]`.
    Split {
        split: u32,
        below: u8,
        at_or_above: u8,
    },
    /// A single contiguous range `start..end` maps to `inside`, everything else
    /// in `0x80..=0x10FFFF` maps to `outside`.
    SingleRange {
        start: u32,
        end: u32,
        inside: u8,
        outside: u8,
    },
    /// Run-length encoded sorted `(start_cp, class_id)` entries starting at
    /// `0x80`. Queried via binary search on non-ASCII code points.
    Runs(Box<[(u32, u8)]>),
}

impl NonAsciiMap {
    #[inline]
    fn classify(&self, c: char) -> u8 {
        let cp = c as u32;
        match self {
            NonAsciiMap::AllSame(class) => *class,
            NonAsciiMap::Split {
                split,
                below,
                at_or_above,
            } => {
                if cp < *split {
                    *below
                } else {
                    *at_or_above
                }
            }
            NonAsciiMap::SingleRange {
                start,
                end,
                inside,
                outside,
            } => {
                if cp >= *start && cp < *end {
                    *inside
                } else {
                    *outside
                }
            }
            NonAsciiMap::Runs(runs) => {
                let idx = runs.partition_point(|&(start, _)| start <= cp);
                runs[idx - 1].1
            }
        }
    }
}

/// Compiled DFA table with pre-multiplied `u16` state offsets.
///
/// State `0` is always the self-looping dead state (non-accepting). Accepting
/// states occupy offsets `>= first_accept`.
pub(crate) struct Dfa {
    /// Maps ASCII bytes `0..128` to their equivalence class. When
    /// `non_ascii_is_dead` is `true`, entries `128..256` also map to the dead
    /// class so any UTF-8 input can be stepped byte-by-byte without branching.
    byte_classes: [u8; 256],
    non_ascii: NonAsciiMap,
    non_ascii_is_dead: bool,
    /// Flattened transition table: `transitions[state_offset + class]`.
    transitions: Box<[u16]>,
    /// Start state offset (`state_idx * stride`).
    start: u16,
    /// First accepting state offset; `state >= first_accept` iff accepting.
    first_accept: u16,
    /// Minimum match length in UTF-8 bytes (a lower bound from `minimum_length`
    /// in characters, since every `char` is at least 1 UTF-8 byte).
    min_bytes: usize,
}

// The size of the transition table, not the tables: a `Regex` prints its
// automata once they are built, a transition table has up to
// `MAX_TRANSITIONS` entries, and the map of the characters beyond ASCII has
// hundreds of runs for a class like `\p{L}`.
impl std::fmt::Debug for Dfa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dfa")
            .field("transitions", &self.transitions.len())
            .field("start", &self.start)
            .field("first_accept", &self.first_accept)
            .field("min_bytes", &self.min_bytes)
            .field("non_ascii_is_dead", &self.non_ascii_is_dead)
            .finish_non_exhaustive()
    }
}

/// Matching mode for `is_match`, determined by top-level non-multiline anchors.
#[derive(Debug)]
pub(crate) enum SearchDfa {
    /// Unanchored `R`: return `true` as soon as an accepting state is entered.
    Unanchored(Dfa),
    /// Start-anchored `^R` (non-multiline): run anchored DFA from position 0
    /// and return `true` as soon as an accepting state is entered.
    Prefix(Dfa),
    /// End-anchored `R$` (non-multiline): run unanchored DFA to the end and
    /// check acceptance at the end.
    Suffix(Dfa),
    /// Both start- and end-anchored `^R$` (non-multiline): identical to
    /// `is_full_match`.
    Full(Dfa),
}

impl SearchDfa {
    #[inline]
    pub(crate) fn is_match(&self, haystack: &str) -> bool {
        match self {
            SearchDfa::Unanchored(dfa) => dfa.is_search_match(haystack),
            SearchDfa::Prefix(dfa) => dfa.is_prefix_match(haystack),
            SearchDfa::Suffix(dfa) => dfa.is_suffix_match(haystack),
            SearchDfa::Full(dfa) => dfa.is_full_match(haystack),
        }
    }
}

/// Fast eligibility check called once in `Regex::new`.
///
/// Does not allocate or build any NFA/DFA; only checks whether the program's
/// operations are of kinds this module can compile (within budgets checked
/// lazily on first match).
pub(crate) fn is_eligible(program: &ReProgram) -> bool {
    if program.optimization_flags & OPT_HASBACKREFS != 0 {
        return false;
    }
    let Some(extracted) = extract_body(program) else {
        return false;
    };
    let case_blind = program.flags.is_case_independent();
    let mut total = 0usize;
    for op in extracted.ops {
        let Some(cost) = count_positions(op, case_blind) else {
            return false;
        };
        total = match total.checked_add(cost) {
            Some(t) if t <= MAX_POSITIONS => t,
            _ => return false,
        };
    }
    true
}

/// Compiles a DFA for `Regex::is_full_match`.
pub(crate) fn compile_full(program: &ReProgram) -> Option<Dfa> {
    let extracted = extract_body(program)?;
    let nfa = build_glushkov(extracted.ops, program.flags.is_case_independent())?;
    let alphabet = build_alphabet(&nfa)?;
    determinize(
        &nfa,
        alphabet,
        DeterminizeMode::Anchored,
        program.minimum_length,
    )
}

/// Compiles a DFA for `Regex::is_match`.
pub(crate) fn compile_search(program: &ReProgram) -> Option<SearchDfa> {
    let extracted = extract_body(program)?;
    let nfa = build_glushkov(extracted.ops, program.flags.is_case_independent())?;
    let alphabet = build_alphabet(&nfa)?;
    match (extracted.anchored_start, extracted.anchored_end) {
        (true, true) => determinize(
            &nfa,
            alphabet,
            DeterminizeMode::Anchored,
            program.minimum_length,
        )
        .map(SearchDfa::Full),
        (true, false) => determinize(
            &nfa,
            alphabet,
            DeterminizeMode::AnchoredStopOnAccept,
            program.minimum_length,
        )
        .map(SearchDfa::Prefix),
        (false, true) => determinize(
            &nfa,
            alphabet,
            DeterminizeMode::UnanchoredKeepAccept,
            program.minimum_length,
        )
        .map(SearchDfa::Suffix),
        (false, false) => determinize(
            &nfa,
            alphabet,
            DeterminizeMode::UnanchoredStopOnAccept,
            program.minimum_length,
        )
        .map(SearchDfa::Unanchored),
    }
}

struct ExtractedBody<'a> {
    ops: &'a [Operation],
    anchored_start: bool,
    anchored_end: bool,
}

fn extract_body(program: &ReProgram) -> Option<ExtractedBody<'_>> {
    if program.optimization_flags & OPT_HASBACKREFS != 0 {
        return None;
    }
    let multi_line = program.flags.is_multi_line();
    let mut anchored_start = false;
    let mut anchored_end = false;

    let ops = match &program.operation {
        Operation::Sequence(seq) => {
            let mut slice = seq.operations.as_slice();
            if matches!(slice.last(), Some(Operation::EndProgram(_))) {
                slice = &slice[..slice.len() - 1];
            }
            if !multi_line {
                while matches!(slice.first(), Some(Operation::Bol(_))) {
                    anchored_start = true;
                    slice = &slice[1..];
                }
                while matches!(slice.last(), Some(Operation::Eol(_))) {
                    anchored_end = true;
                    slice = &slice[..slice.len() - 1];
                }
            }
            slice
        }
        op => std::slice::from_ref(op),
    };

    Some(ExtractedBody {
        ops,
        anchored_start,
        anchored_end,
    })
}

/// Checks whether `op` is supported and returns its unrolled Glushkov position
/// count, or `None` if unsupported or exceeding `MAX_POSITIONS`.
fn count_positions(op: &Operation, case_blind: bool) -> Option<usize> {
    match op {
        Operation::Nothing(_) | Operation::EndProgram(_) => Some(0),
        Operation::Atom(atom) => {
            if case_blind && !atom.atom.is_empty() {
                return None;
            }
            (atom.atom.len() <= MAX_POSITIONS).then_some(atom.atom.len())
        }
        Operation::CharClass(_) => Some(1),
        Operation::Capture(cap) => count_positions(&cap.child_op, case_blind),
        Operation::Sequence(seq) => {
            let mut sum = 0usize;
            for child in &seq.operations {
                sum = sum.checked_add(count_positions(child, case_blind)?)?;
                if sum > MAX_POSITIONS {
                    return None;
                }
            }
            Some(sum)
        }
        Operation::Choice(choice) => {
            let mut sum = 0usize;
            for branch in &choice.branches {
                sum = sum.checked_add(count_positions(branch, case_blind)?)?;
                if sum > MAX_POSITIONS {
                    return None;
                }
            }
            Some(sum)
        }
        Operation::Repeat(r) => count_repeat(&r.operation, r.min, r.max, case_blind),
        Operation::GreedyFixed(r) => {
            if r.len == 0 {
                return None;
            }
            count_repeat(&r.operation, r.min, r.max, case_blind)
        }
        Operation::ReluctantFixed(r) => {
            if r.len == 0 {
                return None;
            }
            count_repeat(&r.operation, r.min, r.max, case_blind)
        }
        Operation::UnambiguousRepeat(r) => {
            match r.operation.as_ref() {
                Operation::Atom(atom) if !atom.atom.is_empty() => {}
                Operation::CharClass(_) => {}
                _ => return None,
            }
            count_repeat(&r.operation, r.min, r.max, case_blind)
        }
        Operation::Bol(_) | Operation::Eol(_) | Operation::BackReference(_) => None,
    }
}

fn count_repeat(child: &Operation, min: usize, max: usize, case_blind: bool) -> Option<usize> {
    let child_cost = count_positions(child, case_blind)?;
    if max == 0 || child_cost == 0 {
        return Some(0);
    }
    let copies = if max == usize::MAX {
        // `min == 0`: one Kleene-star copy; `min >= 1`: `min - 1` required + one `+` copy
        min.max(1)
    } else {
        max
    };
    let total = copies.checked_mul(child_cost)?;
    (total <= MAX_POSITIONS).then_some(total)
}

#[derive(Clone, Copy)]
enum Pred<'a> {
    Char(char),
    Class(&'a CharacterClass),
}

impl Pred<'_> {
    fn same_as(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Pred::Char(a), Pred::Char(b)) => a == b,
            (Pred::Class(a), Pred::Class(b)) => {
                std::ptr::eq(a, b)
                    || (a.ascii_mask() == b.ascii_mask()
                        && a.as_code_point_inversion_list() == b.as_code_point_inversion_list())
            }
            _ => false,
        }
    }

    #[inline]
    fn ascii_mask(&self) -> u128 {
        match *self {
            Pred::Char(c) => {
                let cp = c as u32;
                if cp < 128 {
                    1u128 << cp
                } else {
                    0
                }
            }
            Pred::Class(cc) => cc.ascii_mask(),
        }
    }

    #[inline]
    fn has_non_ascii(&self) -> bool {
        match *self {
            Pred::Char(c) => (c as u32) >= 128,
            Pred::Class(cc) => cc.has_non_ascii(),
        }
    }
}

struct GlushkovNfa<'a> {
    preds: Vec<Pred<'a>>,
    follow: Vec<Bits>,
    start: Bits,
    end_bit: usize,
    words: usize,
}

#[derive(Clone, Copy)]
struct Fragment {
    first: Bits,
    last: Bits,
    nullable: bool,
}

struct NfaBuilder<'a> {
    preds: Vec<Pred<'a>>,
    follow: Vec<Bits>,
    words: usize,
    case_blind: bool,
}

impl<'a> NfaBuilder<'a> {
    fn concat(&mut self, a: Fragment, b: Fragment) -> Fragment {
        let words = self.words;
        a.last.for_each(words, |p| {
            self.follow[p].or_assign(&b.first, words);
        });
        let first = if a.nullable {
            a.first.union(&b.first, words)
        } else {
            a.first
        };
        let last = if b.nullable {
            a.last.union(&b.last, words)
        } else {
            b.last
        };
        Fragment {
            first,
            last,
            nullable: a.nullable && b.nullable,
        }
    }

    fn build(&mut self, op: &'a Operation) -> Fragment {
        match op {
            Operation::Nothing(_) | Operation::EndProgram(_) => Fragment {
                first: Bits::EMPTY,
                last: Bits::EMPTY,
                nullable: true,
            },
            Operation::Atom(atom) => {
                if atom.atom.is_empty() {
                    return Fragment {
                        first: Bits::EMPTY,
                        last: Bits::EMPTY,
                        nullable: true,
                    };
                }
                let p0 = self.preds.len();
                for &c in &atom.atom {
                    self.preds.push(Pred::Char(c));
                }
                for k in 0..atom.atom.len() - 1 {
                    self.follow[p0 + k].set(p0 + k + 1);
                }
                let mut first = Bits::EMPTY;
                first.set(p0);
                let mut last = Bits::EMPTY;
                last.set(p0 + atom.atom.len() - 1);
                Fragment {
                    first,
                    last,
                    nullable: false,
                }
            }
            Operation::CharClass(cc) => {
                let p = self.preds.len();
                self.preds.push(Pred::Class(&cc.character_class));
                let mut bits = Bits::EMPTY;
                bits.set(p);
                Fragment {
                    first: bits,
                    last: bits,
                    nullable: false,
                }
            }
            Operation::Capture(cap) => self.build(&cap.child_op),
            Operation::Sequence(seq) => {
                let mut acc = Fragment {
                    first: Bits::EMPTY,
                    last: Bits::EMPTY,
                    nullable: true,
                };
                for child in &seq.operations {
                    let f = self.build(child);
                    acc = self.concat(acc, f);
                }
                acc
            }
            Operation::Choice(choice) => {
                let words = self.words;
                let mut first = Bits::EMPTY;
                let mut last = Bits::EMPTY;
                let mut nullable = false;
                for branch in &choice.branches {
                    let f = self.build(branch);
                    first.or_assign(&f.first, words);
                    last.or_assign(&f.last, words);
                    nullable |= f.nullable;
                }
                Fragment {
                    first,
                    last,
                    nullable,
                }
            }
            Operation::Repeat(r) => self.build_repeat(&r.operation, r.min, r.max),
            Operation::GreedyFixed(r) => self.build_repeat(&r.operation, r.min, r.max),
            Operation::ReluctantFixed(r) => self.build_repeat(&r.operation, r.min, r.max),
            Operation::UnambiguousRepeat(r) => self.build_repeat(&r.operation, r.min, r.max),
            Operation::Bol(_) | Operation::Eol(_) | Operation::BackReference(_) => {
                unreachable!("rejected by count_positions")
            }
        }
    }

    fn build_repeat(&mut self, child: &'a Operation, min: usize, max: usize) -> Fragment {
        if max == 0 {
            return Fragment {
                first: Bits::EMPTY,
                last: Bits::EMPTY,
                nullable: true,
            };
        }
        // Guard against 0-position operands with huge counts like `(?:){5000}`.
        let child_cost = count_positions(child, self.case_blind).unwrap();
        if child_cost == 0 {
            let mut f = self.build(child);
            if min == 0 {
                f.nullable = true;
            }
            return f;
        }
        let words = self.words;
        if max == usize::MAX {
            if min == 0 {
                let f = self.build(child);
                f.last.for_each(words, |p| {
                    self.follow[p].or_assign(&f.first, words);
                });
                return Fragment {
                    first: f.first,
                    last: f.last,
                    nullable: true,
                };
            }
            // `child{min,}` == `child{min-1} · child+`
            let mut acc = Fragment {
                first: Bits::EMPTY,
                last: Bits::EMPTY,
                nullable: true,
            };
            for _ in 0..min - 1 {
                let f = self.build(child);
                acc = self.concat(acc, f);
            }
            let plus = self.build(child);
            plus.last.for_each(words, |p| {
                self.follow[p].or_assign(&plus.first, words);
            });
            if min == 1 {
                plus
            } else {
                self.concat(acc, plus)
            }
        } else {
            let mut acc = Fragment {
                first: Bits::EMPTY,
                last: Bits::EMPTY,
                nullable: true,
            };
            for _ in 0..min {
                let f = self.build(child);
                acc = self.concat(acc, f);
            }
            // Left-chain optional copies (`A? · A? · ... · A?`) so active
            // positions form suffix chains ordered by inclusion; overlapping
            // starts (e.g. `a[ab]{0,10}c`, `.*foo.{0,40}bar`) then collapse to
            // O(N) DFA states instead of blowing up to 2^N subsets.
            for _ in min..max {
                let mut opt = self.build(child);
                opt.nullable = true;
                acc = self.concat(acc, opt);
            }
            acc
        }
    }
}

fn build_glushkov<'a>(ops: &'a [Operation], case_blind: bool) -> Option<GlushkovNfa<'a>> {
    let mut total_positions = 0usize;
    for op in ops {
        total_positions = total_positions.checked_add(count_positions(op, case_blind)?)?;
        if total_positions > MAX_POSITIONS {
            return None;
        }
    }
    let end_bit = total_positions;
    let words = (end_bit + 1).div_ceil(64);
    let mut builder = NfaBuilder {
        preds: Vec::with_capacity(total_positions),
        follow: vec![Bits::EMPTY; total_positions],
        words,
        case_blind,
    };
    let mut root = Fragment {
        first: Bits::EMPTY,
        last: Bits::EMPTY,
        nullable: true,
    };
    for op in ops {
        let f = builder.build(op);
        root = builder.concat(root, f);
    }
    debug_assert_eq!(builder.preds.len(), total_positions);

    root.last.for_each(words, |p| {
        builder.follow[p].set(end_bit);
    });
    let mut start = root.first;
    if root.nullable {
        start.set(end_bit);
    }

    Some(GlushkovNfa {
        preds: builder.preds,
        follow: builder.follow,
        start,
        end_bit,
        words,
    })
}

struct Alphabet {
    byte_classes: [u8; 256],
    non_ascii: NonAsciiMap,
    non_ascii_is_dead: bool,
    /// For each class `c in 0..num_classes`, the set of NFA positions matching `c`.
    class_pos_masks: Vec<Bits>,
}

fn build_alphabet(nfa: &GlushkovNfa<'_>) -> Option<Alphabet> {
    let words = nfa.words;

    // 1. Deduplicate predicates so repeated classes (e.g. `[0-9]{44}`) are
    // processed once.
    let mut unique_preds: Vec<Pred<'_>> = Vec::new();
    let mut pred_pos_masks: Vec<Bits> = Vec::new();
    for (pos, &pred) in nfa.preds.iter().enumerate() {
        if let Some(idx) = unique_preds.iter().position(|u| u.same_as(&pred)) {
            pred_pos_masks[idx].set(pos);
        } else {
            let mut mask = Bits::EMPTY;
            mask.set(pos);
            unique_preds.push(pred);
            pred_pos_masks.push(mask);
        }
    }

    // 2. Partition ASCII (0..128) via bit-parallel `u128` refinement.
    let ascii_masks: Vec<u128> = unique_preds.iter().map(Pred::ascii_mask).collect();
    let mut parts: Vec<u128> = Vec::with_capacity(16);
    parts.push(u128::MAX);
    for &mask in &ascii_masks {
        if mask == 0 || mask == u128::MAX {
            continue;
        }
        let len = parts.len();
        for i in 0..len {
            let p = parts[i];
            let inside = p & mask;
            if inside != 0 && inside != p {
                parts[i] = inside;
                parts.push(p & !mask);
            }
        }
    }

    let mut byte_classes = [0u8; 256];
    let mut class_pos_masks: Vec<Bits> = Vec::with_capacity(parts.len() + 4);
    let mut sig_to_class: HashMap<Bits, u8> = HashMap::with_capacity(parts.len() + 4);

    for &part in &parts {
        let rep = part.trailing_zeros() as usize;
        let mut pos_mask = Bits::EMPTY;
        for (u, &amask) in ascii_masks.iter().enumerate() {
            if (amask >> rep) & 1 != 0 {
                pos_mask.or_assign(&pred_pos_masks[u], words);
            }
        }
        let class_id = if let Some(&existing) = sig_to_class.get(&pos_mask) {
            existing
        } else {
            if class_pos_masks.len() >= MAX_CLASSES {
                return None;
            }
            let id = class_pos_masks.len() as u8;
            class_pos_masks.push(pos_mask);
            sig_to_class.insert(pos_mask, id);
            id
        };
        let mut bits = part;
        while bits != 0 {
            let b = bits.trailing_zeros() as usize;
            byte_classes[b] = class_id;
            bits &= bits - 1;
        }
    }

    // 3. Partition non-ASCII (`0x80..=0x10FFFF`).
    let non_ascii_pred_indices: Vec<usize> = unique_preds
        .iter()
        .enumerate()
        .filter_map(|(u, p)| p.has_non_ascii().then_some(u))
        .collect();

    if non_ascii_pred_indices.is_empty() {
        let dead_class = intern_class(&mut class_pos_masks, &mut sig_to_class, Bits::EMPTY)?;
        byte_classes[128..256].fill(dead_class);
        return Some(Alphabet {
            byte_classes,
            non_ascii: NonAsciiMap::AllSame(dead_class),
            non_ascii_is_dead: true,
            class_pos_masks,
        });
    }

    if non_ascii_pred_indices.len() > MAX_NON_ASCII_PREDS {
        return None;
    }

    let mut events: Vec<(u32, u64)> = Vec::new();
    for (bit_idx, &u) in non_ascii_pred_indices.iter().enumerate() {
        let bit = 1u64 << bit_idx;
        match unique_preds[u] {
            Pred::Char(c) => {
                let cp = c as u32;
                let needed = 1 + usize::from(cp < 0x10_FFFF);
                if events.len() + needed > MAX_RANGE_EVENTS {
                    return None;
                }
                events.push((cp, bit));
                if cp < 0x10_FFFF {
                    events.push((cp + 1, bit));
                }
            }
            Pred::Class(cc) => {
                for range in cc.as_code_point_inversion_list().iter_ranges() {
                    let end = *range.end();
                    if end < 0x80 {
                        continue;
                    }
                    let start = (*range.start()).max(0x80);
                    let needed = 1 + usize::from(end < 0x10_FFFF);
                    if events.len() + needed > MAX_RANGE_EVENTS {
                        return None;
                    }
                    events.push((start, bit));
                    if end < 0x10_FFFF {
                        events.push((end + 1, bit));
                    }
                }
            }
        }
    }

    events.sort_unstable_by_key(|&(pt, _)| pt);

    let mut active_to_class: HashMap<u64, u8> = HashMap::new();
    let mut runs: Vec<(u32, u8)> = Vec::new();
    let mut active = 0u64;
    let mut cursor = 0x80u32;
    let mut ev_idx = 0usize;

    let mut resolve_active = |active: u64,
                              class_pos_masks: &mut Vec<Bits>,
                              sig_to_class: &mut HashMap<Bits, u8>|
     -> Option<u8> {
        if let Some(&cid) = active_to_class.get(&active) {
            return Some(cid);
        }
        let mut pos_mask = Bits::EMPTY;
        let mut bits = active;
        while bits != 0 {
            let b = bits.trailing_zeros() as usize;
            let u = non_ascii_pred_indices[b];
            pos_mask.or_assign(&pred_pos_masks[u], words);
            bits &= bits - 1;
        }
        let cid = intern_class(class_pos_masks, sig_to_class, pos_mask)?;
        active_to_class.insert(active, cid);
        Some(cid)
    };

    while ev_idx < events.len() {
        let pt = events[ev_idx].0;
        if pt > cursor {
            let cid = resolve_active(active, &mut class_pos_masks, &mut sig_to_class)?;
            if runs.last().is_none_or(|&(_, c)| c != cid) {
                runs.push((cursor, cid));
            }
            cursor = pt;
        }
        while ev_idx < events.len() && events[ev_idx].0 == pt {
            active ^= events[ev_idx].1;
            ev_idx += 1;
        }
    }
    if cursor <= 0x10_FFFF {
        let cid = resolve_active(active, &mut class_pos_masks, &mut sig_to_class)?;
        if runs.last().is_none_or(|&(_, c)| c != cid) {
            runs.push((cursor, cid));
        }
    }

    let (non_ascii, non_ascii_is_dead) = match runs.as_slice() {
        [(_, cid)] => {
            let dead = class_pos_masks[*cid as usize].is_empty(words);
            if dead {
                byte_classes[128..256].fill(*cid);
            }
            (NonAsciiMap::AllSame(*cid), dead)
        }
        [(_, below), (split, at_or_above)] => (
            NonAsciiMap::Split {
                split: *split,
                below: *below,
                at_or_above: *at_or_above,
            },
            false,
        ),
        [(_, outside), (start, inside), (end, outside2)] if outside == outside2 => (
            NonAsciiMap::SingleRange {
                start: *start,
                end: *end,
                inside: *inside,
                outside: *outside,
            },
            false,
        ),
        _ => (NonAsciiMap::Runs(runs.into_boxed_slice()), false),
    };

    Some(Alphabet {
        byte_classes,
        non_ascii,
        non_ascii_is_dead,
        class_pos_masks,
    })
}

fn intern_class(
    class_pos_masks: &mut Vec<Bits>,
    sig_to_class: &mut HashMap<Bits, u8>,
    pos_mask: Bits,
) -> Option<u8> {
    if let Some(&existing) = sig_to_class.get(&pos_mask) {
        return Some(existing);
    }
    if class_pos_masks.len() >= MAX_CLASSES {
        return None;
    }
    let id = class_pos_masks.len() as u8;
    class_pos_masks.push(pos_mask);
    sig_to_class.insert(pos_mask, id);
    Some(id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeterminizeMode {
    Anchored,
    AnchoredStopOnAccept,
    UnanchoredStopOnAccept,
    UnanchoredKeepAccept,
}

impl DeterminizeMode {
    #[inline]
    fn stops_on_accept(self) -> bool {
        matches!(
            self,
            DeterminizeMode::AnchoredStopOnAccept | DeterminizeMode::UnanchoredStopOnAccept
        )
    }
}

fn determinize(
    nfa: &GlushkovNfa<'_>,
    alphabet: Alphabet,
    mode: DeterminizeMode,
    min_bytes: usize,
) -> Option<Dfa> {
    let stride = alphabet.class_pos_masks.len();
    debug_assert!((1..=MAX_CLASSES).contains(&stride));
    let max_states = MAX_DFA_STATES.min(MAX_TRANSITIONS / stride);
    if max_states < 2 {
        return None;
    }

    let words = nfa.words;
    let end_bit = nfa.end_bit;
    let start_bits = nfa.start;

    // Fast path when the start state is already accepting and execution either
    // stops immediately on acceptance (`^R`, `R`) or resets to `start_bits` on
    // every character (`R$`): every input matches.
    if mode != DeterminizeMode::Anchored && start_bits.contains(end_bit) {
        let mut transitions = vec![stride as u16; 2 * stride];
        transitions[..stride].fill(0);
        return Some(Dfa {
            byte_classes: alphabet.byte_classes,
            non_ascii: alphabet.non_ascii,
            non_ascii_is_dead: alphabet.non_ascii_is_dead,
            transitions: transitions.into_boxed_slice(),
            start: stride as u16,
            first_accept: stride as u16,
            min_bytes: 0,
        });
    }

    let mut state_map: HashMap<Bits, u16> = HashMap::new();
    let mut states: Vec<Bits> = Vec::new();
    let mut raw_transitions: Vec<u16> = Vec::new();

    // State 0 is always DEAD (`Bits::EMPTY`).
    state_map.insert(Bits::EMPTY, 0);
    states.push(Bits::EMPTY);
    raw_transitions.resize(stride, 0);

    // For stop-on-accept modes (`^R` and `R`), collapse every accepting set
    // into a single canonical terminal accepting state `{end_bit}` so we never
    // expand past a match.
    let mut terminal_accept = Bits::EMPTY;
    terminal_accept.set(end_bit);

    let start_old = if let Some(&id) = state_map.get(&start_bits) {
        id
    } else {
        let id = states.len() as u16;
        state_map.insert(start_bits, id);
        states.push(start_bits);
        id
    };

    let mut idx = 1usize;
    while idx < states.len() {
        let cur = states[idx];
        // In stop-on-accept modes, the single terminal accept state is a
        // self-loop (runtime returns immediately upon entering it).
        if mode.stops_on_accept() && cur.contains(end_bit) {
            let self_id = idx as u16;
            for _ in 0..stride {
                raw_transitions.push(self_id);
            }
            idx += 1;
            continue;
        }

        for class_mask in &alphabet.class_pos_masks {
            let matched = cur.and(class_mask, words);
            let mut next = Bits::EMPTY;
            matched.for_each(words, |p| {
                next.or_assign(&nfa.follow[p], words);
            });
            match mode {
                DeterminizeMode::Anchored => {}
                DeterminizeMode::AnchoredStopOnAccept => {
                    if next.contains(end_bit) {
                        next = terminal_accept;
                    }
                }
                DeterminizeMode::UnanchoredStopOnAccept => {
                    if next.contains(end_bit) {
                        next = terminal_accept;
                    } else {
                        next.or_assign(&start_bits, words);
                    }
                }
                DeterminizeMode::UnanchoredKeepAccept => {
                    next.or_assign(&start_bits, words);
                }
            }
            let target = if let Some(&existing) = state_map.get(&next) {
                existing
            } else {
                if states.len() >= max_states {
                    return None;
                }
                let id = states.len() as u16;
                state_map.insert(next, id);
                states.push(next);
                id
            };
            raw_transitions.push(target);
        }
        idx += 1;
    }

    // Reorder states so state 0 = DEAD, non-accepting states = 1..first_accept_idx,
    // accepting states = first_accept_idx..num_states, and pre-multiply every
    // state ID by `stride`.
    let num_states = states.len();
    let mut old_to_new_idx = vec![0usize; num_states];
    let mut new_to_old_idx = Vec::with_capacity(num_states);
    new_to_old_idx.push(0);

    for (old, bits) in states.iter().enumerate().skip(1) {
        if !bits.contains(end_bit) {
            old_to_new_idx[old] = new_to_old_idx.len();
            new_to_old_idx.push(old);
        }
    }
    let first_accept_idx = new_to_old_idx.len();
    for (old, bits) in states.iter().enumerate().skip(1) {
        if bits.contains(end_bit) {
            old_to_new_idx[old] = new_to_old_idx.len();
            new_to_old_idx.push(old);
        }
    }

    let mut transitions = Vec::with_capacity(num_states * stride);
    for &old in &new_to_old_idx {
        let row = &raw_transitions[old * stride..(old + 1) * stride];
        for &target_old in row {
            transitions.push((old_to_new_idx[target_old as usize] * stride) as u16);
        }
    }

    let start = (old_to_new_idx[start_old as usize] * stride) as u16;
    let first_accept = (first_accept_idx * stride) as u16;

    Some(Dfa {
        byte_classes: alphabet.byte_classes,
        non_ascii: alphabet.non_ascii,
        non_ascii_is_dead: alphabet.non_ascii_is_dead,
        transitions: transitions.into_boxed_slice(),
        start,
        first_accept,
        min_bytes,
    })
}

/// Checks whether all 16 bytes in `chunk` are ASCII (`< 0x80`).
#[inline(always)]
fn chunk16_is_ascii(chunk: &[u8; 16]) -> bool {
    let lo = u64::from_ne_bytes([
        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
    ]);
    let hi = u64::from_ne_bytes([
        chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
    ]);
    ((lo | hi) & 0x8080_8080_8080_8080) == 0
}

impl Dfa {
    /// Whole-string match (`is_full_match`, and `^R$` for `is_match`).
    #[inline]
    pub(crate) fn is_full_match(&self, haystack: &str) -> bool {
        let bytes = haystack.as_bytes();
        if bytes.len() < self.min_bytes {
            return false;
        }
        let transitions = &self.transitions;
        let byte_classes = &self.byte_classes;
        let mut state = self.start;

        if self.non_ascii_is_dead {
            let (chunks, rem) = bytes.as_chunks::<16>();
            for chunk in chunks {
                for &b in chunk {
                    state = transitions[state as usize + byte_classes[b as usize] as usize];
                }
                if state == 0 {
                    return false;
                }
            }
            for &b in rem {
                state = transitions[state as usize + byte_classes[b as usize] as usize];
            }
            return state >= self.first_accept;
        }

        let (chunks, _) = bytes.as_chunks::<16>();
        let mut offset = 0usize;
        for chunk in chunks {
            if !chunk16_is_ascii(chunk) {
                return self.full_match_utf8(state, &haystack[offset..]);
            }
            for &b in chunk {
                state = transitions[state as usize + byte_classes[b as usize] as usize];
            }
            if state == 0 {
                return false;
            }
            offset += 16;
        }
        while offset < bytes.len() {
            let b = bytes[offset];
            if b >= 0x80 {
                return self.full_match_utf8(state, &haystack[offset..]);
            }
            state = transitions[state as usize + byte_classes[b as usize] as usize];
            offset += 1;
        }
        state >= self.first_accept
    }

    #[cold]
    fn full_match_utf8(&self, mut state: u16, rest: &str) -> bool {
        let transitions = &self.transitions;
        let byte_classes = &self.byte_classes;
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            let class = if b < 0x80 {
                i += 1;
                byte_classes[b as usize] as usize
            } else {
                let ch = rest[i..].chars().next().unwrap();
                i += ch.len_utf8();
                self.non_ascii.classify(ch) as usize
            };
            state = transitions[state as usize + class];
            if state == 0 {
                return false;
            }
        }
        state >= self.first_accept
    }

    /// Unanchored search (`is_match` for `R`).
    #[inline]
    pub(crate) fn is_search_match(&self, haystack: &str) -> bool {
        if self.start >= self.first_accept {
            return true;
        }
        let bytes = haystack.as_bytes();
        if bytes.len() < self.min_bytes {
            return false;
        }
        let transitions = &self.transitions;
        let byte_classes = &self.byte_classes;
        let first_accept = self.first_accept;
        let start = self.start;
        let mut state = start;

        if self.non_ascii_is_dead {
            let (chunks, rem) = bytes.as_chunks::<16>();
            for chunk in chunks {
                if state == start && self.stays_in_start(chunk) {
                    continue;
                }
                for &b in chunk {
                    state = transitions[state as usize + byte_classes[b as usize] as usize];
                    if state >= first_accept {
                        return true;
                    }
                }
            }
            for &b in rem {
                state = transitions[state as usize + byte_classes[b as usize] as usize];
                if state >= first_accept {
                    return true;
                }
            }
            return false;
        }

        let (chunks, _) = bytes.as_chunks::<16>();
        let mut i = 0usize;
        for chunk in chunks {
            if state == start && chunk16_is_ascii(chunk) && self.stays_in_start(chunk) {
                i += 16;
                continue;
            }
            for &b in chunk {
                if b >= 0x80 {
                    return self.search_match_utf8(state, &haystack[i..]);
                }
                state = transitions[state as usize + byte_classes[b as usize] as usize];
                if state >= first_accept {
                    return true;
                }
                i += 1;
            }
        }
        while i < bytes.len() {
            let b = bytes[i];
            if b >= 0x80 {
                return self.search_match_utf8(state, &haystack[i..]);
            }
            state = transitions[state as usize + byte_classes[b as usize] as usize];
            if state >= first_accept {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Whether every byte of `chunk` leaves the automaton of an unanchored
    /// search in its start state.
    ///
    /// In the start state no match is under way, and a byte that leaves the
    /// automaton there changes nothing, so a chunk of such bytes is passed
    /// over. A step of the automaton waits for the state the byte before it
    /// led to; the sixteen lookups here depend on the bytes alone, and the
    /// processor runs them side by side. A search for a literal goes through
    /// the text that does not hold its first character several times faster
    /// than by stepping; the test is made only when the automaton is in its
    /// start state where a chunk begins, so a search that is in the middle of
    /// a match most of the time does not pay for it.
    ///
    /// The chunk must be ASCII unless `non_ascii_is_dead`: only then do the
    /// bytes beyond ASCII have a class, the one no position accepts, which
    /// leads an unanchored automaton back to its start state like any other
    /// byte that matches nothing.
    #[inline(always)]
    fn stays_in_start(&self, chunk: &[u8; 16]) -> bool {
        let start = self.start;
        let row = start as usize;
        let mut leaves = 0u16;
        for &b in chunk {
            leaves |= self.transitions[row + self.byte_classes[b as usize] as usize] ^ start;
        }
        leaves == 0
    }

    #[cold]
    fn search_match_utf8(&self, mut state: u16, rest: &str) -> bool {
        let transitions = &self.transitions;
        let byte_classes = &self.byte_classes;
        let first_accept = self.first_accept;
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            let class = if b < 0x80 {
                i += 1;
                byte_classes[b as usize] as usize
            } else {
                let ch = rest[i..].chars().next().unwrap();
                i += ch.len_utf8();
                self.non_ascii.classify(ch) as usize
            };
            state = transitions[state as usize + class];
            if state >= first_accept {
                return true;
            }
        }
        false
    }

    /// Start-anchored search (`is_match` for non-multiline `^R`).
    #[inline]
    pub(crate) fn is_prefix_match(&self, haystack: &str) -> bool {
        if self.start >= self.first_accept {
            return true;
        }
        let bytes = haystack.as_bytes();
        if bytes.len() < self.min_bytes {
            return false;
        }
        let transitions = &self.transitions;
        let byte_classes = &self.byte_classes;
        let first_accept = self.first_accept;
        let mut state = self.start;

        if self.non_ascii_is_dead {
            for &b in bytes {
                state = transitions[state as usize + byte_classes[b as usize] as usize];
                if state >= first_accept {
                    return true;
                }
                if state == 0 {
                    return false;
                }
            }
            return false;
        }

        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            let class = if b < 0x80 {
                i += 1;
                byte_classes[b as usize] as usize
            } else {
                let ch = haystack[i..].chars().next().unwrap();
                i += ch.len_utf8();
                self.non_ascii.classify(ch) as usize
            };
            state = transitions[state as usize + class];
            if state >= first_accept {
                return true;
            }
            if state == 0 {
                return false;
            }
        }
        false
    }

    /// End-anchored search (`is_match` for non-multiline `R$`).
    #[inline]
    pub(crate) fn is_suffix_match(&self, haystack: &str) -> bool {
        if self.start >= self.first_accept {
            return true;
        }
        let bytes = haystack.as_bytes();
        if bytes.len() < self.min_bytes {
            return false;
        }
        let transitions = &self.transitions;
        let byte_classes = &self.byte_classes;
        let start = self.start;
        let mut state = start;

        if self.non_ascii_is_dead {
            let (chunks, rem) = bytes.as_chunks::<16>();
            for chunk in chunks {
                if state == start && self.stays_in_start(chunk) {
                    continue;
                }
                for &b in chunk {
                    state = transitions[state as usize + byte_classes[b as usize] as usize];
                }
            }
            for &b in rem {
                state = transitions[state as usize + byte_classes[b as usize] as usize];
            }
            return state >= self.first_accept;
        }

        // The chunks of ASCII at the head of the haystack by the byte, the
        // rest by the character.
        let (chunks, _) = bytes.as_chunks::<16>();
        let mut i = 0usize;
        for chunk in chunks {
            if !chunk16_is_ascii(chunk) {
                break;
            }
            if state != start || !self.stays_in_start(chunk) {
                for &b in chunk {
                    state = transitions[state as usize + byte_classes[b as usize] as usize];
                }
            }
            i += 16;
        }
        while i < bytes.len() {
            let b = bytes[i];
            let class = if b < 0x80 {
                i += 1;
                byte_classes[b as usize] as usize
            } else {
                let ch = haystack[i..].chars().next().unwrap();
                i += ch.len_utf8();
                self.non_ascii.classify(ch) as usize
            };
            state = transitions[state as usize + class];
        }
        state >= self.first_accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::re_compiler::ReCompiler;
    use crate::re_flags::{Language, ReFlags};
    use crate::re_matcher::ReMatcher;
    use crate::Regex;

    fn compile_prog(pattern: &str, flags: &str, language: Language) -> ReProgram {
        let re_flags = ReFlags::new(flags, language).unwrap();
        ReCompiler::new(pattern.chars().collect(), re_flags)
            .compile()
            .unwrap()
    }

    fn assert_matches_oracle(pattern: &str, flags: &str, language: Language, haystacks: &[&str]) {
        let prog = compile_prog(pattern, flags, language);
        let full_dfa = compile_full(&prog);
        let search_dfa = compile_search(&prog);
        let regex = match language {
            Language::Xsd => Regex::xsd(pattern, flags),
            Language::XPath => Regex::xpath(pattern, flags),
            Language::XPath20 => Regex::xpath20(pattern, flags),
        }
        .unwrap();

        for &h in haystacks {
            let exp_full = ReMatcher::new_for_answer(&prog, h).is_full_match();
            let exp_search = ReMatcher::new_for_answer(&prog, h).is_match();

            if let Some(dfa) = &full_dfa {
                assert_eq!(
                    dfa.is_full_match(h),
                    exp_full,
                    "full_dfa mismatch for {pattern:?} ({flags:?}, {language:?}) on {h:?}"
                );
            }
            if let Some(dfa) = &search_dfa {
                assert_eq!(
                    dfa.is_match(h),
                    exp_search,
                    "search_dfa mismatch for {pattern:?} ({flags:?}, {language:?}) on {h:?}"
                );
            }
            assert_eq!(
                regex.is_full_match(h),
                exp_full,
                "Regex::is_full_match mismatch for {pattern:?} on {h:?}"
            );
            assert_eq!(
                regex.is_match(h),
                exp_search,
                "Regex::is_match mismatch for {pattern:?} on {h:?}"
            );
        }
    }

    // The searches that are not anchored at the start pass over the bytes
    // that leave the automaton in its start state without stepping it: a
    // match at every offset of fillers that hold no first character, only
    // first characters, false starts, and characters beyond ASCII, for
    // patterns whose automaton sends those characters to the start state by
    // the byte and for patterns that have to decode them.
    #[test]
    fn unanchored_search_passes_over_what_cannot_begin_a_match() {
        let patterns = [
            "needle",
            "needle$",
            "ne+dle",
            "[0-9]{3}-[0-9]{4}",
            "[0-9]{3}-[0-9]{4}$",
            "n*e",
            "(ab|b)c$",
            r"\d+-",
            r"\d+-$",
            r"\p{Lu}n",
            "[^n]e$",
            "é+n",
            "(n|é)$",
            // a byte stepped twice, or not at all, changes these answers
            r"\d{2}-",
            r"ab\p{Lu}",
            r"\d\.+$",
            r"\d\.{3}x$",
            "b[.]+c",
        ];
        let fillers = [
            "",
            "x",
            "the quick brown fox jumps over the lazy dog",
            "nnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnn",
            "nenenee nee need needl needlneedl 555-019 55-0199",
            "съешь ещё этих мягких булок",
            "naïve née ne\u{301}edle ٣٣٣-٣٣٣٣ 😀n",
            "........................................",
        ];
        let needles = [
            "", "needle", "neeedle", "555-0199", "e", "bc", "abc", "12-", "Én", "ée", "én", "1-",
            "abÉ", "1", "b",
        ];
        // Seventeen lengths of each filler in front, so that the match and the
        // end of the haystack fall at every offset of a chunk of sixteen bytes.
        let mut haystacks = Vec::new();
        for before in fillers {
            for after in ["", fillers[3], fillers[6], fillers[7]] {
                for needle in needles {
                    for (cut, _) in before.char_indices().take(17) {
                        haystacks.push(format!("{}{needle}{after}", &before[cut..]));
                    }
                    haystacks.push(format!("{needle}{after}"));
                }
            }
        }
        let haystacks: Vec<&str> = haystacks.iter().map(String::as_str).collect();
        for pattern in patterns {
            let search = compile_search(&compile_prog(pattern, "", Language::XPath));
            assert!(
                matches!(
                    search,
                    Some(SearchDfa::Unanchored(_) | SearchDfa::Suffix(_))
                ),
                "{pattern}"
            );
            assert_matches_oracle(pattern, "", Language::XPath, &haystacks);
        }
    }

    #[test]
    fn dfa_handles_real_xsd_and_unicode_patterns() {
        let long_valid = "A ".repeat(150) + "B";
        let long_invalid = "A ".repeat(150) + " ";
        let tstring = "[!-\u{FF}]{1}[ -\u{FF}]{0,}[!-\u{FF}]{1}|[!-\u{FF}]{1}";
        let prog = compile_prog(tstring, "", Language::Xsd);
        let dfa = compile_full(&prog).expect("TString must compile to DFA");
        assert!(matches!(
            dfa.non_ascii,
            NonAsciiMap::Split { split: 0x100, .. }
        ));
        assert_matches_oracle(
            tstring,
            "",
            Language::Xsd,
            &[
                "",
                " ",
                "A",
                "AB",
                "A B",
                " A",
                "A ",
                "CAFÉ AÇÚCAR Nº 1",
                "CAFÉ\u{100}A",
                "\u{80}",
                "\u{FF}",
                "\u{100}",
                &long_valid,
                &long_invalid,
            ],
        );

        let words = r"(\p{L}+\s?)+";
        assert!(compile_full(&compile_prog(words, "", Language::Xsd)).is_some());
        let long_words = "palavra ação ".repeat(40) + "fim";
        assert_matches_oracle(
            words,
            "",
            Language::Xsd,
            &[
                "",
                "a",
                "Uma frase com acentuação gráfica",
                "123",
                "abc  def",
                &long_words,
            ],
        );
    }

    #[test]
    fn dfa_handles_anchors_and_multiline_correctly() {
        let haystacks = &["", "a", "ab", "ba", "aba", "a\nb", "\na", "a\n", "éa", "aé"];
        for (pat, flags, expect_dfa) in [
            ("^a$", "", true),
            ("^a", "", true),
            ("a$", "", true),
            ("^$", "", true),
            ("^", "", true),
            ("$", "", true),
            ("^^a$$", "", true),
            ("^a*$", "", true),
            ("^a*", "", true),
            ("a*$", "", true),
            ("^[0-9]{2}$", "", true),
            ("[0-9]{2}$", "", true),
            ("^[0-9]{2}", "", true),
            ("^a$", "m", false),
            ("^a", "m", false),
            ("a$", "m", false),
            ("(^a|b)", "", false),
            ("a($|b)", "", false),
            ("$^", "", false),
        ] {
            let prog = compile_prog(pat, flags, Language::XPath);
            assert_eq!(
                is_eligible(&prog),
                expect_dfa,
                "eligibility mismatch for {pat:?} ({flags:?})"
            );
            assert_matches_oracle(pat, flags, Language::XPath, haystacks);
        }
    }

    #[test]
    fn dfa_handles_unicode_boundaries_and_empty_classes() {
        // Single non-ASCII char at U+10FFFF and U+0080
        let max_char = "\u{10FFFF}";
        let latin1_start = "\u{80}";
        let bmp_edge = "\u{FFFF}";
        let astral = "\u{1D538}";
        let astral_range = "[\u{1D538}-\u{1D53B}]+";
        assert!(matches!(
            compile_full(&compile_prog(astral_range, "", Language::Xsd))
                .unwrap()
                .non_ascii,
            NonAsciiMap::SingleRange {
                start: 0x1D538,
                end: 0x1D53C,
                ..
            }
        ));
        assert_matches_oracle(
            astral_range,
            "",
            Language::Xsd,
            &[
                "",
                "a",
                astral,
                "\u{1D538}\u{1D53B}",
                "\u{1D53C}",
                "\u{1D537}",
                max_char,
            ],
        );
        assert_matches_oracle(
            max_char,
            "",
            Language::Xsd,
            &["", "a", max_char, "\u{10FFFE}", latin1_start, bmp_edge],
        );
        assert_matches_oracle(
            latin1_start,
            "",
            Language::Xsd,
            &["", "\x7F", latin1_start, "\u{81}", max_char],
        );
        // Empty character class (empty language)
        assert_matches_oracle("[a-[a]]", "", Language::Xsd, &["", "a", "b", "é", max_char]);
        // Pure-ASCII pattern on UTF-8 haystacks (verifies non_ascii_is_dead)
        let prog = compile_prog("[0-9]{2}", "", Language::XPath);
        assert!(compile_full(&prog).unwrap().non_ascii_is_dead);
        assert_matches_oracle(
            "[0-9]{2}",
            "",
            Language::XPath,
            &["", "12", "é12", "12é", "1é2", "éé", "\u{1D538}99\u{10FFFF}"],
        );
        assert_matches_oracle(
            "[0-9]{2}$",
            "",
            Language::XPath,
            &["", "12", "é12", "12é", "1é2", "éé", "\u{1D538}99"],
        );
    }

    #[test]
    fn dfa_respects_case_blind_and_budget_limits() {
        // Case-blind CharClass works in DFA; case-blind Atom defers to fallback.
        let cc_prog = compile_prog("[a-z]+", "i", Language::XPath);
        assert!(is_eligible(&cc_prog));
        assert_matches_oracle(
            "[a-z]+",
            "i",
            Language::XPath,
            &["abc", "ABC", "AbC", "k\u{212A}K", "123", "a\u{212A}"],
        );

        let atom_prog = compile_prog("abk", "i", Language::XPath);
        assert!(!is_eligible(&atom_prog));
        assert_matches_oracle(
            "abk",
            "i",
            Language::XPath,
            &["abk", "ABK", "AB\u{212A}", "ac"],
        );

        // Huge bounded count exceeds MAX_POSITIONS -> ineligible (O(1) bailout).
        let huge = compile_prog("(a?){5000}", "", Language::Xsd);
        assert!(!is_eligible(&huge));
        assert_matches_oracle("(a?){5000}", "", Language::Xsd, &["", "aaa", "ab"]);

        // Exponential DFA state blowup exceeds MAX_DFA_STATES -> compile_full returns None.
        let exp = compile_prog("[ab]*a[ab]{12}", "", Language::Xsd);
        assert!(is_eligible(&exp));
        assert!(compile_full(&exp).is_none());
        assert_matches_oracle(
            "[ab]*a[ab]{12}",
            "",
            Language::Xsd,
            &["abbbbbbbbbbbb", "bbbbbbbbbbbbb", "aaabbbbbbbbbbbb"],
        );

        // Zero-position operand with huge count does not loop or exceed budget.
        let empty_rep = compile_prog("(?:){5000}", "", Language::XPath);
        assert!(compile_full(&empty_rep).is_some());
        assert_matches_oracle("(?:){5000}", "", Language::XPath, &["", "a"]);
    }

    #[test]
    fn dfa_concurrent_lazy_init() {
        let re =
            std::sync::Arc::new(Regex::xsd(r"[a-zA-Z]{2}[0-9]{2}[a-zA-Z0-9]{11,30}", "").unwrap());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let re = std::sync::Arc::clone(&re);
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        assert!(re.is_full_match("IT60X0542811101000000123456"));
                        assert!(!re.is_full_match("INVALID"));
                        assert!(re.is_match("prefix IT60X0542811101000000123456 suffix"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn dfa_differential_random_including_anchors_and_long_haystacks() {
        // SplitMix64 RNG
        let mut seed = 0xDFA0_2026_1223u64;
        let mut next_u64 = || {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let atoms = [
            "a",
            "b",
            "ab",
            "é",
            "\u{1D538}",
            "[a-c]",
            "[^b]",
            "\\d",
            "[0-9]",
            "\\p{Lu}",
            "\\s",
            ".",
            "[!-\u{FF}]",
            "[a-z-[b]]",
        ];
        let quants = ["", "", "?", "*", "+", "{2}", "{0,3}", "{1,2}", "{2,}"];
        let h_chars = [
            'a',
            'b',
            'c',
            'A',
            '1',
            ' ',
            '\n',
            'é',
            '\u{100}',
            '\u{1D538}',
        ];

        let mut dfa_full_checked = 0usize;
        let mut dfa_search_checked = 0usize;

        for case in 0..1_500usize {
            let xpath = (next_u64() & 1) == 0;
            let language = if xpath {
                Language::XPath
            } else {
                Language::Xsd
            };
            let flags = if xpath {
                match next_u64() % 6 {
                    0 => "s",
                    1 => "m",
                    2 => "i",
                    _ => "",
                }
            } else {
                ""
            };

            let mut pat = String::new();
            if xpath && (next_u64() % 4 == 0) {
                pat.push('^');
            }
            let branches = 1 + (next_u64() % 3) as usize;
            for b in 0..branches {
                if b > 0 {
                    pat.push('|');
                }
                let pieces = 1 + (next_u64() % 4) as usize;
                for _ in 0..pieces {
                    let atom = atoms[(next_u64() as usize) % atoms.len()];
                    let q = quants[(next_u64() as usize) % quants.len()];
                    if (next_u64() % 5) == 0 {
                        pat.push('(');
                        pat.push_str(atom);
                        pat.push(')');
                    } else {
                        pat.push_str(atom);
                    }
                    pat.push_str(q);
                }
            }
            if xpath && (next_u64() % 4 == 0) {
                pat.push('$');
            }

            let Ok(re_flags) = ReFlags::new(flags, language) else {
                continue;
            };
            let Ok(prog) = ReCompiler::new(pat.chars().collect(), re_flags).compile() else {
                continue;
            };
            let full_dfa = compile_full(&prog);
            let search_dfa = compile_search(&prog);

            // Generate short, medium, and occasional >127-char haystacks.
            let num_h = 8;
            for hi in 0..num_h {
                let len = if hi == 0 {
                    0
                } else if hi == 7 && case % 20 == 0 {
                    135 + (next_u64() % 30) as usize
                } else {
                    1 + (next_u64() % 18) as usize
                };
                let h: String = (0..len)
                    .map(|_| h_chars[(next_u64() as usize) % h_chars.len()])
                    .collect();

                let exp_full = ReMatcher::new_for_answer(&prog, &h).is_full_match();
                let exp_search = ReMatcher::new_for_answer(&prog, &h).is_match();

                if let Some(dfa) = &full_dfa {
                    dfa_full_checked += 1;
                    assert_eq!(
                        dfa.is_full_match(&h),
                        exp_full,
                        "full_dfa mismatch: pat={pat:?} flags={flags:?} lang={language:?} h={h:?}"
                    );
                }
                if let Some(dfa) = &search_dfa {
                    dfa_search_checked += 1;
                    assert_eq!(
                        dfa.is_match(&h),
                        exp_search,
                        "search_dfa mismatch: pat={pat:?} flags={flags:?} lang={language:?} h={h:?}"
                    );
                }
            }
        }
        assert!(dfa_full_checked > 5_000, "{dfa_full_checked}");
        assert!(dfa_search_checked > 5_000, "{dfa_search_checked}");
    }

    #[test]
    fn prefix_search_stops_on_accept_without_exhausting_state_budget() {
        let pat = "^([ab]|[ab]*a[ab]{12})";
        let prog = compile_prog(pat, "", Language::XPath);
        let search = compile_search(&prog).expect("prefix search must compile within state cap");
        let SearchDfa::Prefix(dfa) = &search else {
            panic!("expected SearchDfa::Prefix");
        };
        let stride = dfa.byte_classes.iter().copied().max().unwrap_or(0) as usize + 1;
        let num_states = dfa.transitions.len() / stride;
        assert!(num_states <= 16, "unexpected state count {num_states}");

        let long_a = "a".repeat(160);
        let long_b = "b".repeat(160);
        let long_c = format!("c{}", "a".repeat(160));
        assert_matches_oracle(
            pat,
            "",
            Language::XPath,
            &["", "a", "b", "c", "ab", &long_a, &long_b, &long_c],
        );

        // Non-accepting intermediate prefix states are still expanded accurately.
        assert_matches_oracle(
            "^a{1,2}b",
            "",
            Language::XPath,
            &["", "a", "aa", "ab", "aab", "aaab", "abx", "aabx", "baab"],
        );
    }

    #[test]
    fn bitset_word_boundaries_and_bounded_repeat_255() {
        for n in [63usize, 64, 65, 127, 128, 129, 191, 192, 193, 254, 255] {
            let pat = format!("a{{{n}}}");
            let prog = compile_prog(&pat, "", Language::Xsd);
            assert!(is_eligible(&prog), "{pat} should be eligible");
            assert!(compile_full(&prog).is_some(), "{pat} should build full DFA");
            assert!(
                compile_search(&prog).is_some(),
                "{pat} should build search DFA"
            );
            let exact = "a".repeat(n);
            let short = "a".repeat(n - 1);
            let long = "a".repeat(n + 1);
            let bad_end = format!("{}b", "a".repeat(n - 1));
            let wrapped = format!("x{exact}y");
            assert_matches_oracle(
                &pat,
                "",
                Language::Xsd,
                &["", &short, &exact, &long, &bad_end, &wrapped],
            );
        }

        // 256 positions exceeds MAX_POSITIONS (255) and falls back cleanly.
        let over = compile_prog("a{256}", "", Language::Xsd);
        assert!(!is_eligible(&over));
        let a256 = "a".repeat(256);
        let a255 = "a".repeat(255);
        assert_matches_oracle("a{256}", "", Language::Xsd, &[&a255, &a256]);

        // Bounded repeat `[ab]{1,255}` builds a compact DFA.
        let prog = compile_prog("[ab]{1,255}", "", Language::Xsd);
        assert!(compile_full(&prog).is_some());
        let s127 = "ab".repeat(63) + "a";
        let s255 = "ab".repeat(127) + "a";
        let s256 = "ab".repeat(128);
        assert_matches_oracle(
            "[ab]{1,255}",
            "",
            Language::Xsd,
            &["", "a", "b", "c", &s127, &s255, &s256],
        );
    }

    #[test]
    fn overlapping_bounded_repeats_stay_within_dfa_state_budget() {
        for (pat, samples) in [
            (
                "a[ab]{0,10}c",
                &[
                    "",
                    "ac",
                    "aabbaabbc",
                    "aaaaaaaaaaaac",
                    "xaaaaaaaaaacx",
                    "aababababab",
                ][..],
            ),
            (
                "a.{0,32}c",
                &[
                    "",
                    "ac",
                    "a12345678901234567890123456789012c",
                    "a123456789012345678901234567890123c",
                    "xxa12345c",
                ],
            ),
            (
                "foo.{0,40}bar",
                &[
                    "",
                    "foobar",
                    "fooxxxxxfoobar",
                    "foo1234567890123456789012345678901234567890bar",
                    "foo12345678901234567890123456789012345678901bar",
                ],
            ),
            (
                ".*foo.{0,40}bar",
                &[
                    "",
                    "foobar",
                    "zzzfooxxxfooyyybar",
                    "zzzfoo1234567890123456789012345678901234567890bar",
                    "zzzfoo12345678901234567890123456789012345678901bar",
                ],
            ),
        ] {
            let prog = compile_prog(pat, "", Language::XPath);
            assert!(
                compile_full(&prog).is_some(),
                "{pat} must compile full DFA within state cap"
            );
            assert!(
                compile_search(&prog).is_some(),
                "{pat} must compile search DFA within state cap"
            );
            assert_matches_oracle(pat, "", Language::XPath, samples);
        }
    }

    #[test]
    fn range_event_budget_enforced_for_char_and_class_regardless_of_order() {
        // Compute exact non-ASCII event count for `\p{L}`.
        let letter_prog = compile_prog(r"\p{L}", "", Language::Xsd);
        let Operation::Sequence(seq) = &letter_prog.operation else {
            panic!("expected sequence");
        };
        let Operation::CharClass(cc) = &seq.operations[0] else {
            panic!("expected char class");
        };
        let events_per_letter: usize = cc
            .character_class
            .as_code_point_inversion_list()
            .iter_ranges()
            .filter(|r| *r.end() >= 0x80)
            .map(|r| 1 + usize::from(*r.end() < 0x10_FFFF))
            .sum();

        // Add distinct `\p{L}` variants until one more non-ASCII char pushes
        // events strictly past `MAX_RANGE_EVENTS`.
        let classes_needed = MAX_RANGE_EVENTS / events_per_letter;
        let rem = MAX_RANGE_EVENTS - classes_needed * events_per_letter;
        // Build `classes_needed` distinct classes (each adding a distinct PUA
        // char so deduplication keeps them separate and adds 2 events each).
        let mut class_parts: Vec<String> = Vec::new();
        let mut total_events = 0usize;
        for i in 0..classes_needed {
            let pua = char::from_u32(0xE000 + (i as u32) * 2).unwrap();
            let ev = events_per_letter + 2;
            if total_events + ev > MAX_RANGE_EVENTS {
                break;
            }
            class_parts.push(format!("[\\p{{L}}{pua}]"));
            total_events += ev;
        }
        // Pad with disjoint single-char non-ASCII ranges (`2` events each) until
        // `total_events` is within 1 of `MAX_RANGE_EVENTS`.
        let mut pad_cp = 0xE200u32;
        let mut pad_chars = String::new();
        while total_events + 2 <= MAX_RANGE_EVENTS {
            pad_chars.push(char::from_u32(pad_cp).unwrap());
            pad_cp += 2;
            total_events += 2;
        }
        if !pad_chars.is_empty() {
            class_parts.push(format!("[{pad_chars}]"));
        }
        let _ = rem;
        assert!(
            total_events == MAX_RANGE_EVENTS || total_events + 1 == MAX_RANGE_EVENTS,
            "total_events={total_events}"
        );

        let extra_char = '\u{E800}'; // needs 2 events, pushing past MAX_RANGE_EVENTS
        let classes_str = class_parts.join("");
        let char_last = format!("{classes_str}{extra_char}");
        let char_first = format!("{extra_char}{classes_str}");

        assert!(
            compile_full(&compile_prog(&char_last, "", Language::Xsd)).is_none(),
            "Pred::Char after Pred::Class must enforce MAX_RANGE_EVENTS"
        );
        assert!(
            compile_full(&compile_prog(&char_first, "", Language::Xsd)).is_none(),
            "Pred::Char before Pred::Class must enforce MAX_RANGE_EVENTS"
        );
    }

    // Extended DFA differential test for release runs:
    // `cargo test --release -p regexml-fork dfa_differential_large -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dfa_differential_large() {
        let mut seed = 0xDFA1_2026_1223u64;
        let mut next_u64 = || {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let atoms = [
            "a",
            "b",
            "c",
            "ab",
            "é",
            "\u{1D538}",
            "[a-c]",
            "[^b]",
            "\\d",
            "[0-9]",
            "\\p{Lu}",
            "\\s",
            ".",
            "[!-\u{FF}]",
            "[a-z-[b]]",
        ];
        let quants = ["", "", "?", "*", "+", "{2}", "{0,3}", "{1,2}", "{2,}"];
        let h_chars = [
            'a',
            'b',
            'c',
            'A',
            '1',
            ' ',
            '\n',
            'é',
            '\u{100}',
            '\u{1D538}',
        ];

        let mut full_checked = 0usize;
        let mut search_checked = 0usize;

        for case in 0..50_000usize {
            let xpath = (next_u64() & 1) == 0;
            let language = if xpath {
                Language::XPath
            } else {
                Language::Xsd
            };
            let flags = if xpath {
                match next_u64() % 6 {
                    0 => "s",
                    1 => "m",
                    2 => "i",
                    _ => "",
                }
            } else {
                ""
            };

            let mut pat = String::new();
            if xpath && (next_u64() % 4 == 0) {
                pat.push('^');
            }
            let branches = 1 + (next_u64() % 3) as usize;
            for b in 0..branches {
                if b > 0 {
                    pat.push('|');
                }
                let pieces = 1 + (next_u64() % 4) as usize;
                for _ in 0..pieces {
                    let atom = atoms[(next_u64() as usize) % atoms.len()];
                    let q = quants[(next_u64() as usize) % quants.len()];
                    if (next_u64() % 5) == 0 {
                        pat.push('(');
                        pat.push_str(atom);
                        pat.push(')');
                    } else {
                        pat.push_str(atom);
                    }
                    pat.push_str(q);
                }
            }
            if xpath && (next_u64() % 4 == 0) {
                pat.push('$');
            }

            let Ok(re_flags) = ReFlags::new(flags, language) else {
                continue;
            };
            let Ok(prog) = ReCompiler::new(pat.chars().collect(), re_flags).compile() else {
                continue;
            };
            let full_dfa = compile_full(&prog);
            let search_dfa = compile_search(&prog);

            for hi in 0..10 {
                let len = if hi == 0 {
                    0
                } else if hi == 9 && case % 50 == 0 {
                    135 + (next_u64() % 30) as usize
                } else {
                    1 + (next_u64() % 18) as usize
                };
                let h: String = (0..len)
                    .map(|_| h_chars[(next_u64() as usize) % h_chars.len()])
                    .collect();

                let exp_full = ReMatcher::new_for_answer(&prog, &h).is_full_match();
                let exp_search = ReMatcher::new_for_answer(&prog, &h).is_match();

                if let Some(dfa) = &full_dfa {
                    full_checked += 1;
                    assert_eq!(
                        dfa.is_full_match(&h),
                        exp_full,
                        "full_dfa mismatch: pat={pat:?} flags={flags:?} lang={language:?} h={h:?}"
                    );
                }
                if let Some(dfa) = &search_dfa {
                    search_checked += 1;
                    assert_eq!(
                        dfa.is_match(&h),
                        exp_search,
                        "search_dfa mismatch: pat={pat:?} flags={flags:?} lang={language:?} h={h:?}"
                    );
                }
            }
        }
        eprintln!(
            "dfa_differential_large: {full_checked} full_dfa + {search_checked} search_dfa pairs, 0 mismatches"
        );
        assert!(full_checked > 250_000, "{full_checked}");
        assert!(search_checked > 250_000, "{search_checked}");
    }
}
