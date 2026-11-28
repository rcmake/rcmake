use rcmake_base::ByteSlice as _;

use crate::parse::{Atom, ByteClass, Expression, Piece, Repeat};
use crate::{Captures, MAX_CAPTURE_SLOTS, MatchOptions, RegexLimit};

type Span = Option<(usize, usize)>;

/// Number of haystack bytes charged as one step during SIMD literal prefilter / reverse scans.
const SCAN_BYTES_PER_STEP: usize = 16;

/// Maximum number of deduplicated leading literal prefixes kept in [`MultiLiteralPrefilter`].
const MAX_PREFILTER_PREFIXES: usize = 256;

/// Compiled regex bytecode and sound prefilter metadata.
#[derive(Debug)]
pub(crate) struct Compiled {
    instructions: Box<[Instruction]>,
    anchored_start: bool,
    prefilter: Prefilter,
    required_literal: Option<Box<[u8]>>,
    pub(crate) num_disjoint_slots: usize,
}

/// Sound start-position prefilter that skips offsets guaranteed not to start any match.
#[derive(Debug)]
enum Prefilter {
    /// No start-position prefilter (nullable pattern or any byte can start a match).
    None,
    /// Every match must begin with this non-empty byte sequence.
    SingleLiteral(Box<[u8]>),
    /// Every match must begin with one of these non-empty byte sequences.
    MultiLiteral(MultiLiteralPrefilter),
    /// Every match must begin with a byte in this proper non-empty subset of `0..=255`.
    StartBytes(ByteSetScanner),
}

/// Fast scanner for the next occurrence of any byte in a non-empty proper subset of `0..=255`.
#[derive(Clone, Copy, Debug)]
enum ByteSetScanner {
    One(u8),
    Two(u8, u8),
    Three(u8, u8, u8),
    Bitset([u64; 4]),
}

impl ByteSetScanner {
    fn from_bits(bits: [u64; 4]) -> Option<Self> {
        let count: u32 = bits.iter().map(|word| word.count_ones()).sum();
        if count == 0 || count == 256 {
            return None;
        }
        if count <= 3 {
            let mut found = [0u8; 3];
            let mut len = 0usize;
            for (word_idx, &word) in bits.iter().enumerate() {
                let mut remaining = word;
                while remaining != 0 {
                    let bit = remaining.trailing_zeros() as usize;
                    if let Some(slot) = found.get_mut(len) {
                        *slot = (word_idx * 64 + bit) as u8;
                        len += 1;
                    }
                    remaining &= remaining - 1;
                }
            }
            let [b0, b1, b2] = found;
            return Some(match len {
                1 => Self::One(b0),
                2 => Self::Two(b0, b1),
                _ => Self::Three(b0, b1, b2),
            });
        }
        Some(Self::Bitset(bits))
    }

    #[inline]
    fn find_in(&self, slice: &[u8]) -> Option<usize> {
        match *self {
            Self::One(b0) => slice.find_byte(b0),
            Self::Two(b0, b1) => slice.find_byteset([b0, b1]),
            Self::Three(b0, b1, b2) => slice.find_byteset([b0, b1, b2]),
            Self::Bitset(bits) => {
                let [w0, w1, w2, w3] = bits;
                slice.iter().position(|&byte| {
                    let word = match byte >> 6 {
                        0 => w0,
                        1 => w1,
                        2 => w2,
                        _ => w3,
                    };
                    (word & (1u64 << (byte & 63))) != 0
                })
            }
        }
    }
}

/// Bucket metadata for prefixes sharing a common first byte in [`MultiLiteralPrefilter`].
#[derive(Clone, Copy, Debug, Default)]
struct PrefixBucket {
    start: u16,
    end: u16,
    /// Longest common prefix length shared by `prefixes[start..end]` (`>= 1` when non-empty).
    common_len: u16,
}

/// Compact multi-literal prefilter indexed by first byte with per-bucket common-prefix rejection.
#[derive(Debug)]
struct MultiLiteralPrefilter {
    first_bytes: ByteSetScanner,
    prefixes: Box<[Box<[u8]>]>,
    buckets: Box<[PrefixBucket; 256]>,
    min_len: usize,
}

/// Outcome of checking a first-byte bucket in [`MultiLiteralPrefilter::matches_at`].
enum PrefixMatch {
    /// A prefix in the bucket matched; `cmp_bytes` counts every comparison byte performed
    /// (including the shared prefix, any earlier failed bucket prefixes, and the matched suffix).
    Matched { cmp_bytes: usize },
    /// No prefix in the bucket matched; `cmp_bytes` counts every comparison byte performed.
    NoMatch { cmp_bytes: usize },
    /// Checking the bucket would exceed the remaining comparison-byte allowance.
    LimitExceeded,
}

/// Outcome of comparing two equal-length byte slices within a comparison budget.
enum BoundedEq {
    /// All bytes matched; value is the number of bytes compared.
    Matched(usize),
    /// A mismatch occurred within the budget; value is the number of bytes compared (inclusive).
    Mismatch(usize),
    /// All bytes up to the remaining budget matched, but the slice continues past the budget.
    BudgetExhausted,
}

/// Compare two equal-length slices in a single pass, inspecting at most `limit` bytes.
#[inline]
fn bounded_eq(hay_slice: &[u8], needle_slice: &[u8], limit: usize) -> BoundedEq {
    let check_len = needle_slice.len().min(limit);
    let hay_prefix = hay_slice.get(..check_len).unwrap_or_default();
    let needle_prefix = needle_slice.get(..check_len).unwrap_or_default();
    for (idx, (&a, &b)) in hay_prefix.iter().zip(needle_prefix.iter()).enumerate() {
        if a != b {
            return BoundedEq::Mismatch(idx + 1);
        }
    }
    if check_len < needle_slice.len() {
        return BoundedEq::BudgetExhausted;
    }
    BoundedEq::Matched(check_len)
}

impl MultiLiteralPrefilter {
    fn from_sorted_minimized(prefixes: Vec<Box<[u8]>>) -> Option<Self> {
        if prefixes.len() < 2 || prefixes.len() > MAX_PREFILTER_PREFIXES {
            return None;
        }
        let mut first_bits = [0u64; 4];
        let mut min_len = usize::MAX;
        let mut buckets = Box::new([PrefixBucket::default(); 256]);
        let mut idx = 0usize;
        while let Some(first_pref) = prefixes.get(idx) {
            let &first_byte = first_pref.first()?;
            if let Some(word) = first_bits.get_mut(usize::from(first_byte >> 6)) {
                *word |= 1u64 << (first_byte & 63);
            }
            let start = idx;
            let mut common_len = first_pref.len();
            min_len = min_len.min(first_pref.len());
            idx += 1;
            while let Some(next_pref) = prefixes.get(idx) {
                if next_pref.first() != Some(&first_byte) {
                    break;
                }
                min_len = min_len.min(next_pref.len());
                common_len = first_pref
                    .iter()
                    .zip(next_pref.iter())
                    .take(common_len)
                    .take_while(|(a, b)| a == b)
                    .count();
                idx += 1;
            }
            let Ok(start_u16) = u16::try_from(start) else {
                return None;
            };
            let Ok(end_u16) = u16::try_from(idx) else {
                return None;
            };
            let common_u16 = u16::try_from(common_len).unwrap_or(u16::MAX);
            if let Some(slot) = buckets.get_mut(usize::from(first_byte)) {
                *slot = PrefixBucket {
                    start: start_u16,
                    end: end_u16,
                    common_len: common_u16,
                };
            }
        }
        let first_bytes = ByteSetScanner::from_bits(first_bits)?;
        if min_len == 0 || min_len == usize::MAX {
            return None;
        }
        Some(Self {
            first_bytes,
            prefixes: prefixes.into_boxed_slice(),
            buckets,
            min_len,
        })
    }

    /// Check whether any prefix starting with `first_byte` matches `rest`, inspecting at most
    /// `max_cmp_bytes` comparison bytes across the bucket.
    #[inline]
    fn matches_at(&self, first_byte: u8, rest: &[u8], max_cmp_bytes: usize) -> PrefixMatch {
        let Some(&bucket) = self.buckets.get(usize::from(first_byte)) else {
            return PrefixMatch::NoMatch { cmp_bytes: 0 };
        };
        let start = usize::from(bucket.start);
        let end = usize::from(bucket.end);
        let Some(group) = self.prefixes.get(start..end) else {
            return PrefixMatch::NoMatch { cmp_bytes: 0 };
        };
        let Some(first_prefix) = group.first() else {
            return PrefixMatch::NoMatch { cmp_bytes: 0 };
        };
        let common_len = usize::from(bucket.common_len);
        let mut cmp_bytes = 0usize;
        if common_len > 1 {
            let common = first_prefix.get(1..common_len).unwrap_or_default();
            let Some(rest_common) = rest.get(1..common_len) else {
                return if max_cmp_bytes == 0 {
                    PrefixMatch::LimitExceeded
                } else {
                    PrefixMatch::NoMatch { cmp_bytes: 1 }
                };
            };
            match bounded_eq(rest_common, common, max_cmp_bytes) {
                BoundedEq::Matched(compared) => cmp_bytes = cmp_bytes.saturating_add(compared),
                BoundedEq::Mismatch(compared) => {
                    return PrefixMatch::NoMatch {
                        cmp_bytes: cmp_bytes.saturating_add(compared),
                    };
                }
                BoundedEq::BudgetExhausted => return PrefixMatch::LimitExceeded,
            }
        }
        if group.len() == 1 && first_prefix.len() == common_len {
            return PrefixMatch::Matched { cmp_bytes };
        }
        for prefix in group {
            let suffix = prefix.get(common_len..).unwrap_or_default();
            if suffix.is_empty() {
                return PrefixMatch::Matched { cmp_bytes };
            }
            let avail = max_cmp_bytes.saturating_sub(cmp_bytes);
            if avail == 0 {
                return PrefixMatch::LimitExceeded;
            }
            let Some(rest_suffix) = rest.get(common_len..prefix.len()) else {
                cmp_bytes = cmp_bytes.saturating_add(1);
                continue;
            };
            match bounded_eq(rest_suffix, suffix, avail) {
                BoundedEq::Matched(compared) => {
                    cmp_bytes = cmp_bytes.saturating_add(compared);
                    return PrefixMatch::Matched { cmp_bytes };
                }
                BoundedEq::Mismatch(compared) => {
                    cmp_bytes = cmp_bytes.saturating_add(compared);
                }
                BoundedEq::BudgetExhausted => return PrefixMatch::LimitExceeded,
            }
        }
        PrefixMatch::NoMatch { cmp_bytes }
    }

    /// Bounded forward search for the next position `>= from` matching any prefix, charging
    /// scanned bytes and all prefix comparison bytes to `budget`.
    fn find_next(
        &self,
        hay: &[u8],
        from: usize,
        budget: &mut u64,
    ) -> Result<Option<usize>, RegexLimit> {
        let Some(tail) = hay.get(from..) else {
            return Ok(None);
        };
        if tail.len() < self.min_len {
            charge_step(budget, 1)?;
            return Ok(None);
        }
        let cap = max_scan_bytes(*budget);
        if cap == 0 {
            return Err(RegexLimit);
        }
        let max_rel = tail.len() - self.min_len;
        let mut rel = 0usize;
        let mut work = 0usize;
        while rel <= max_rel {
            let remaining_cap = cap.saturating_sub(work);
            if remaining_cap == 0 {
                *budget = 0;
                return Err(RegexLimit);
            }
            let search_end = rel.saturating_add(remaining_cap).min(max_rel + 1);
            let Some(window) = tail.get(rel..search_end) else {
                break;
            };
            let Some(hit) = self.first_bytes.find_in(window) else {
                work = work.saturating_add(window.len());
                if search_end <= max_rel {
                    *budget = 0;
                    return Err(RegexLimit);
                }
                charge_scan(budget, work, true)?;
                return Ok(None);
            };
            let pos_rel = rel + hit;
            // Account for skipped bytes plus the candidate's first byte before checking suffixes.
            work = work.saturating_add(hit).saturating_add(1);
            let Some(rest) = tail.get(pos_rel..) else {
                break;
            };
            let Some(&first_byte) = rest.first() else {
                break;
            };
            let remaining_for_match = cap.saturating_sub(work);
            match self.matches_at(first_byte, rest, remaining_for_match) {
                PrefixMatch::Matched { cmp_bytes } => {
                    let total_work = work.saturating_add(cmp_bytes);
                    charge_scan(budget, total_work, false)?;
                    return Ok(Some(from + pos_rel));
                }
                PrefixMatch::NoMatch { cmp_bytes } => {
                    work = work.saturating_add(cmp_bytes);
                    rel = pos_rel + 1;
                    if rel > max_rel {
                        break;
                    }
                    if work >= cap {
                        *budget = 0;
                        return Err(RegexLimit);
                    }
                }
                PrefixMatch::LimitExceeded => {
                    *budget = 0;
                    return Err(RegexLimit);
                }
            }
        }
        charge_scan(budget, work, true)?;
        Ok(None)
    }
}

#[derive(Debug)]
enum Instruction {
    Literal(Box<[u8]>),
    Class(Box<ByteClass>),
    Any,
    /// Greedy `.*` (`min == 0`) or `.+` (`min == 1`) whose next mandatory consuming
    /// instruction (skipping `Open`/`Close`/`Jump`) is `Instruction::Literal` at
    /// `literal_pc`. Jumps to `after_pc` at each candidate position in reverse order.
    GreedyAnyUntilLiteral {
        min: usize,
        after_pc: usize,
        literal_pc: usize,
    },
    /// Greedy `.*` (`min == 0`) or `.+` (`min == 1`) whose next mandatory instruction
    /// (skipping `Open`/`Close`/`Jump`) is `Instruction::End`.
    GreedyAnyToEnd {
        min: usize,
        after_pc: usize,
    },
    /// Greedy `[class]*` (`min == 0`) or `[class]+` (`min == 1`) whose next mandatory
    /// instruction cannot match any byte in `class` (disjoint literal/class or `End`),
    /// so backtracking into earlier positions of the run can never succeed.
    /// `slot` indexes directly into `Scratch::class_stops`, and `stop_scanner` scans for the
    /// first byte NOT in `class`.
    GreedyClassDisjoint {
        min: usize,
        after_pc: usize,
        slot: usize,
        stop_scanner: ByteSetScanner,
    },
    Start,
    End,
    Open(usize),
    Close(usize),
    Split(usize),
    Jump(usize),
    Accept,
}

pub(crate) fn compile(expression: Expression<'_>) -> Compiled {
    let anchored_start = is_start_anchored(&expression);
    let prefilter = if anchored_start {
        Prefilter::None
    } else {
        extract_prefilter(&expression)
    };
    let candidate_required = if anchored_start || !matches!(prefilter, Prefilter::None) {
        None
    } else {
        required_literal(&expression).map(Box::from)
    };

    let mut compiler = Compiler(Vec::new());
    compiler.expression(expression);
    compiler.emit(Instruction::Accept);
    optimize_greedy_any(&mut compiler.0);
    let num_disjoint_slots = optimize_greedy_class(&mut compiler.0);
    // Only pre-scan backwards for a required literal when the pattern begins with
    // an unbounded greedy `.*`/`.+`, where even offset 0 must reach the end of the
    // haystack. Non-`.*` patterns (such as `a?z`) must try offset 0 first.
    let required_literal = if starts_with_greedy_any(&compiler.0) {
        candidate_required
    } else {
        None
    };
    Compiled {
        instructions: compiler.0.into_boxed_slice(),
        anchored_start,
        prefilter,
        required_literal,
        num_disjoint_slots,
    }
}

fn extract_prefilter(expression: &Expression<'_>) -> Prefilter {
    let mut raw_prefixes = Vec::new();
    if expr_leading_literals(expression, &mut raw_prefixes, MAX_PREFILTER_PREFIXES, 0)
        && !raw_prefixes.is_empty()
    {
        raw_prefixes.sort();
        let mut minimized: Vec<Box<[u8]>> = Vec::with_capacity(raw_prefixes.len());
        for prefix in raw_prefixes {
            if minimized
                .last()
                .is_some_and(|prev| prefix.starts_with(prev))
            {
                continue;
            }
            minimized.push(prefix.into_boxed_slice());
        }
        if minimized.len() == 1
            && let Some(single) = minimized.pop()
        {
            return Prefilter::SingleLiteral(single);
        }
        if let Some(multi) = MultiLiteralPrefilter::from_sorted_minimized(minimized) {
            return Prefilter::MultiLiteral(multi);
        }
    }

    let mut start_bits = [0u64; 4];
    let nullable = expr_start_bytes(expression, &mut start_bits, 0);
    if !nullable && let Some(scanner) = ByteSetScanner::from_bits(start_bits) {
        return Prefilter::StartBytes(scanner);
    }

    Prefilter::None
}

fn expr_leading_literals(
    expression: &Expression<'_>,
    out: &mut Vec<Vec<u8>>,
    limit: usize,
    depth: usize,
) -> bool {
    if expression.branches.is_empty() {
        return false;
    }
    for branch in &expression.branches {
        if !branch_leading_literals(branch, out, limit, depth) {
            return false;
        }
    }
    true
}

fn branch_leading_literals(
    branch: &[Piece<'_>],
    out: &mut Vec<Vec<u8>>,
    limit: usize,
    depth: usize,
) -> bool {
    let mut prefix = Vec::new();
    for piece in branch {
        match (&piece.atom, &piece.repeat) {
            (Atom::Start, _) if prefix.is_empty() => {
                // `^` consumes 0 bytes; the following piece still begins at the match start.
                continue;
            }
            (Atom::Literal(bytes), Repeat::Once) => {
                prefix.extend_from_slice(bytes);
            }
            (Atom::Literal(bytes), Repeat::OneOrMore) => {
                prefix.extend_from_slice(bytes);
                break;
            }
            (Atom::Group(_, inner), Repeat::Once | Repeat::OneOrMore) if prefix.is_empty() => {
                if depth >= MAX_CAPTURE_SLOTS {
                    return false;
                }
                return expr_leading_literals(inner, out, limit, depth + 1);
            }
            _ => break,
        }
    }
    if prefix.is_empty() || out.len() >= limit {
        return false;
    }
    out.push(prefix);
    true
}

fn insert_byte_bit(bits: &mut [u64; 4], byte: u8) {
    if let Some(word) = bits.get_mut(usize::from(byte >> 6)) {
        *word |= 1u64 << (byte & 63);
    }
}

fn union_bits(dst: &mut [u64; 4], src: [u64; 4]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d |= s;
    }
}

/// Collect all possible first bytes of a non-empty match of `expression` into `bits`,
/// returning `true` if `expression` is nullable (can match 0 bytes without consuming input).
fn expr_start_bytes(expression: &Expression<'_>, bits: &mut [u64; 4], depth: usize) -> bool {
    if expression.branches.is_empty() || depth > MAX_CAPTURE_SLOTS {
        return true;
    }
    let mut nullable = false;
    for branch in &expression.branches {
        nullable |= branch_start_bytes(branch, bits, depth);
    }
    nullable
}

fn branch_start_bytes(branch: &[Piece<'_>], bits: &mut [u64; 4], depth: usize) -> bool {
    for piece in branch {
        let atom_nullable = match &piece.atom {
            Atom::Literal(bytes) => {
                if let Some(&first) = bytes.first() {
                    insert_byte_bit(bits, first);
                    false
                } else {
                    true
                }
            }
            Atom::Class(class) => {
                union_bits(bits, class.bits());
                false
            }
            Atom::Any => {
                *bits = [u64::MAX; 4];
                false
            }
            Atom::Start | Atom::End => true,
            Atom::Group(_, inner) => expr_start_bytes(inner, bits, depth + 1),
        };
        let piece_nullable =
            atom_nullable || matches!(piece.repeat, Repeat::Optional | Repeat::ZeroOrMore);
        if !piece_nullable {
            return false;
        }
    }
    true
}

fn starts_with_greedy_any(instructions: &[Instruction]) -> bool {
    let mut pc = 0;
    while let Some(instruction) = instructions.get(pc) {
        match instruction {
            Instruction::Open(_) => pc += 1,
            Instruction::GreedyAnyUntilLiteral { .. } | Instruction::GreedyAnyToEnd { .. } => {
                return true;
            }
            _ => return false,
        }
    }
    false
}

fn is_start_anchored(expression: &Expression<'_>) -> bool {
    !expression.branches.is_empty()
        && expression
            .branches
            .iter()
            .all(|branch| branch_start_anchored(branch))
}

fn branch_start_anchored(branch: &[Piece<'_>]) -> bool {
    let Some(first) = branch.first() else {
        return false;
    };
    if !matches!(first.repeat, Repeat::Once | Repeat::OneOrMore) {
        return false;
    }
    match &first.atom {
        Atom::Start => true,
        Atom::Group(_, inner) => is_start_anchored(inner),
        _ => false,
    }
}

fn required_literal<'a>(expression: &Expression<'a>) -> Option<&'a [u8]> {
    let [branch] = expression.branches.as_slice() else {
        return None;
    };
    let mut best: Option<&'a [u8]> = None;
    for piece in branch {
        if !matches!(piece.repeat, Repeat::Once | Repeat::OneOrMore) {
            continue;
        }
        let candidate = match &piece.atom {
            Atom::Literal(bytes) if !bytes.is_empty() => Some(*bytes),
            Atom::Group(_, inner) => required_literal(inner),
            _ => None,
        };
        if let Some(lit) = candidate
            && best.is_none_or(|current| lit.len() > current.len())
        {
            best = Some(lit);
        }
    }
    best
}

enum NextMandatory {
    Literal(usize),
    Class(usize),
    End,
    Other,
}

fn next_mandatory(instructions: &[Instruction], mut pc: usize) -> NextMandatory {
    let mut visited = 0;
    while visited < instructions.len() {
        visited += 1;
        match instructions.get(pc) {
            Some(Instruction::Open(_) | Instruction::Close(_)) => pc += 1,
            Some(Instruction::Jump(target)) => pc = *target,
            Some(Instruction::Literal(bytes)) if !bytes.is_empty() => {
                return NextMandatory::Literal(pc);
            }
            Some(Instruction::Class(_)) => return NextMandatory::Class(pc),
            Some(Instruction::End) => return NextMandatory::End,
            _ => return NextMandatory::Other,
        }
    }
    NextMandatory::Other
}

/// Replace greedy `.*` (`Split(pc+3); Any; Jump(pc)`) and `.+` (`Any; Split(pc+3); Jump(pc)`)
/// entry instructions in place when followed by a mandatory literal or `$` anchor.
///
/// Instruction indices never shift, so all existing `Split`/`Jump` targets remain valid.
fn optimize_greedy_any(instructions: &mut [Instruction]) {
    let len = instructions.len();
    for pc in 0..len {
        let min = match (
            instructions.get(pc),
            instructions.get(pc + 1),
            instructions.get(pc + 2),
        ) {
            (
                Some(Instruction::Split(exit)),
                Some(Instruction::Any),
                Some(Instruction::Jump(back)),
            ) if *exit == pc + 3 && *back == pc => Some(0),
            (
                Some(Instruction::Any),
                Some(Instruction::Split(exit)),
                Some(Instruction::Jump(back)),
            ) if *exit == pc + 3 && *back == pc => Some(1),
            _ => None,
        };
        let Some(min) = min else {
            continue;
        };
        let after_pc = pc + 3;
        match next_mandatory(instructions, after_pc) {
            NextMandatory::Literal(literal_pc) => {
                if let Some(slot) = instructions.get_mut(pc) {
                    *slot = Instruction::GreedyAnyUntilLiteral {
                        min,
                        after_pc,
                        literal_pc,
                    };
                }
            }
            NextMandatory::End => {
                if let Some(slot) = instructions.get_mut(pc) {
                    *slot = Instruction::GreedyAnyToEnd { min, after_pc };
                }
            }
            NextMandatory::Class(_) | NextMandatory::Other => {}
        }
    }
}

/// Replace greedy `[class]*` and `[class]+` entry instructions in place when the next
/// mandatory instruction is disjoint from `class` (e.g. `[^:]*: File exists` or `[^\n]*$`).
///
/// Assigns each rewritten instruction a dense `slot` index and returns the total slot count.
fn optimize_greedy_class(instructions: &mut [Instruction]) -> usize {
    let len = instructions.len();
    let mut next_slot = 0usize;
    for pc in 0..len {
        let candidate = match (
            instructions.get(pc),
            instructions.get(pc + 1),
            instructions.get(pc + 2),
        ) {
            (
                Some(Instruction::Split(exit)),
                Some(Instruction::Class(class)),
                Some(Instruction::Jump(back)),
            ) if *exit == pc + 3 && *back == pc => Some((0usize, class.bits())),
            (
                Some(Instruction::Class(class)),
                Some(Instruction::Split(exit)),
                Some(Instruction::Jump(back)),
            ) if *exit == pc + 3 && *back == pc => Some((1usize, class.bits())),
            _ => None,
        };
        let Some((min, class_bits)) = candidate else {
            continue;
        };
        let after_pc = pc + 3;
        let is_disjoint = match next_mandatory(instructions, after_pc) {
            NextMandatory::End => true,
            NextMandatory::Literal(literal_pc) => {
                if let Some(Instruction::Literal(bytes)) = instructions.get(literal_pc)
                    && let Some(&first_byte) = bytes.first()
                {
                    let word = class_bits
                        .get(usize::from(first_byte >> 6))
                        .copied()
                        .unwrap_or(0);
                    (word & (1u64 << (first_byte & 63))) == 0
                } else {
                    false
                }
            }
            NextMandatory::Class(next_pc) => {
                if let Some(Instruction::Class(next_class)) = instructions.get(next_pc) {
                    class_bits
                        .iter()
                        .zip(next_class.bits())
                        .all(|(a, b)| (*a & b) == 0)
                } else {
                    false
                }
            }
            NextMandatory::Other => false,
        };
        if !is_disjoint {
            continue;
        }
        let [w0, w1, w2, w3] = class_bits;
        let Some(stop_scanner) = ByteSetScanner::from_bits([!w0, !w1, !w2, !w3]) else {
            continue;
        };
        if let Some(instr) = instructions.get_mut(pc) {
            let slot = next_slot;
            next_slot += 1;
            *instr = Instruction::GreedyClassDisjoint {
                min,
                after_pc,
                slot,
                stop_scanner,
            };
        }
    }
    next_slot
}

struct Compiler(Vec<Instruction>);

impl Compiler {
    fn expression(&mut self, expression: Expression<'_>) {
        let mut branches = expression.branches.into_iter().peekable();
        let mut exits = Vec::new();
        while let Some(branch) = branches.next() {
            let split = branches
                .peek()
                .is_some()
                .then(|| self.emit(Instruction::Split(0)));
            for piece in branch {
                self.piece(piece);
            }
            if let Some(split) = split {
                exits.push(self.emit(Instruction::Jump(0)));
                self.patch(split, Instruction::Split(self.0.len()));
            }
        }
        for exit in exits {
            self.patch(exit, Instruction::Jump(self.0.len()));
        }
    }

    fn piece(&mut self, piece: Piece<'_>) {
        let start = self.0.len();
        let split = matches!(piece.repeat, Repeat::Optional | Repeat::ZeroOrMore)
            .then(|| self.emit(Instruction::Split(0)));
        self.atom(piece.atom);
        match piece.repeat {
            Repeat::ZeroOrMore => {
                self.emit(Instruction::Jump(start));
            }
            Repeat::OneOrMore => {
                let exit = self.0.len() + 2;
                self.emit(Instruction::Split(exit));
                self.emit(Instruction::Jump(start));
            }
            Repeat::Optional | Repeat::Once => {}
        }
        if let Some(split) = split {
            self.patch(split, Instruction::Split(self.0.len()));
        }
    }

    fn atom(&mut self, atom: Atom<'_>) {
        let instruction = match atom {
            Atom::Literal(bytes) => Instruction::Literal(Box::from(bytes)),
            Atom::Class(class) => Instruction::Class(Box::new(class)),
            Atom::Any => Instruction::Any,
            Atom::Start => Instruction::Start,
            Atom::End => Instruction::End,
            Atom::Group(slot, expression) => {
                self.emit(Instruction::Open(slot));
                self.expression(expression);
                Instruction::Close(slot)
            }
        };
        self.emit(instruction);
    }

    fn emit(&mut self, instruction: Instruction) -> usize {
        let pc = self.0.len();
        self.0.push(instruction);
        pc
    }

    fn patch(&mut self, pc: usize, instruction: Instruction) {
        if let Some(target) = self.0.get_mut(pc) {
            *target = instruction;
        }
    }
}

pub(crate) fn find(
    compiled: &Compiled,
    hay: &[u8],
    start: usize,
    options: MatchOptions,
    budget: &mut u64,
    scratch: &mut Scratch,
) -> Result<Option<Captures>, RegexLimit> {
    if *budget == 0 {
        return Err(RegexLimit);
    }
    if start > hay.len() {
        return Ok(None);
    }
    scratch.reset_class_stops(compiled.num_disjoint_slots);
    let bol = if options.bol_at_start { start } else { 0 };
    if compiled.anchored_start {
        if start > bol {
            charge_step(budget, 1)?;
            return Ok(None);
        }
        let mut vm = Vm {
            program: &compiled.instructions,
            hay,
            bol,
            skip_empty_at: (!options.allow_empty_at_start).then_some(start),
            required_hint: None,
            budget,
            scratch,
        };
        return vm.run(start);
    }

    match &compiled.prefilter {
        Prefilter::None => {}
        Prefilter::SingleLiteral(lit) => {
            let mut cursor = start;
            let mut vm = Vm {
                program: &compiled.instructions,
                hay,
                bol,
                skip_empty_at: (!options.allow_empty_at_start).then_some(start),
                required_hint: None,
                budget,
                scratch,
            };
            while let Some(attempt) = find_next_literal(hay, cursor, lit, vm.budget)? {
                if let Some(captures) = vm.run(attempt)? {
                    return Ok(Some(captures));
                }
                cursor = attempt.saturating_add(1);
            }
            return Ok(None);
        }
        Prefilter::MultiLiteral(multi) => {
            let mut cursor = start;
            let mut vm = Vm {
                program: &compiled.instructions,
                hay,
                bol,
                skip_empty_at: (!options.allow_empty_at_start).then_some(start),
                required_hint: None,
                budget,
                scratch,
            };
            while let Some(attempt) = multi.find_next(hay, cursor, vm.budget)? {
                if let Some(captures) = vm.run(attempt)? {
                    return Ok(Some(captures));
                }
                cursor = attempt.saturating_add(1);
            }
            return Ok(None);
        }
        Prefilter::StartBytes(scanner) => {
            let mut cursor = start;
            let mut vm = Vm {
                program: &compiled.instructions,
                hay,
                bol,
                skip_empty_at: (!options.allow_empty_at_start).then_some(start),
                required_hint: None,
                budget,
                scratch,
            };
            while let Some(attempt) = find_next_start_byte(hay, cursor, scanner, vm.budget)? {
                if let Some(captures) = vm.run(attempt)? {
                    return Ok(Some(captures));
                }
                cursor = attempt.saturating_add(1);
            }
            return Ok(None);
        }
    }

    let (max_attempt, required_hint) = if let Some(lit) = compiled.required_literal.as_deref() {
        match find_last_literal(hay, start, hay.len(), lit, budget)? {
            Some(last_pos) => (last_pos, Some((lit, last_pos))),
            None => return Ok(None),
        }
    } else {
        (hay.len(), None)
    };

    let mut vm = Vm {
        program: &compiled.instructions,
        hay,
        bol,
        skip_empty_at: (!options.allow_empty_at_start).then_some(start),
        required_hint,
        budget,
        scratch,
    };
    for attempt in start..=max_attempt {
        if let Some(captures) = vm.run(attempt)? {
            return Ok(Some(captures));
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) fn find_unprefiltered(
    compiled: &Compiled,
    hay: &[u8],
    start: usize,
    options: MatchOptions,
    budget: &mut u64,
    scratch: &mut Scratch,
) -> Result<Option<Captures>, RegexLimit> {
    if *budget == 0 {
        return Err(RegexLimit);
    }
    if start > hay.len() {
        return Ok(None);
    }
    scratch.reset_class_stops(compiled.num_disjoint_slots);
    let bol = if options.bol_at_start { start } else { 0 };
    let mut vm = Vm {
        program: &compiled.instructions,
        hay,
        bol,
        skip_empty_at: (!options.allow_empty_at_start).then_some(start),
        required_hint: None,
        budget,
        scratch,
    };
    for attempt in start..=hay.len() {
        if let Some(captures) = vm.run(attempt)? {
            return Ok(Some(captures));
        }
    }
    Ok(None)
}

/// Bounded forward search for the next byte matching `scanner` in `hay[from..]`, charging scan
/// work to `budget`.
fn find_next_start_byte(
    hay: &[u8],
    from: usize,
    scanner: &ByteSetScanner,
    budget: &mut u64,
) -> Result<Option<usize>, RegexLimit> {
    let Some(tail) = hay.get(from..) else {
        return Ok(None);
    };
    if tail.is_empty() {
        charge_step(budget, 1)?;
        return Ok(None);
    }
    let cap = max_scan_bytes(*budget);
    if cap == 0 {
        return Err(RegexLimit);
    }
    let window_len = cap.min(tail.len());
    let window = tail.get(..window_len).unwrap_or(tail);
    if let Some(rel) = scanner.find_in(window) {
        charge_scan(budget, rel, false)?;
        return Ok(Some(from + rel));
    }
    if window_len < tail.len() {
        *budget = 0;
        return Err(RegexLimit);
    }
    charge_scan(budget, tail.len(), true)?;
    Ok(None)
}

fn charge_step(budget: &mut u64, steps: u64) -> Result<(), RegexLimit> {
    *budget = budget.checked_sub(steps).ok_or(RegexLimit)?;
    Ok(())
}

fn max_scan_bytes(budget: u64) -> usize {
    usize::try_from(budget.saturating_mul(SCAN_BYTES_PER_STEP as u64)).unwrap_or(usize::MAX)
}

fn charge_scan(budget: &mut u64, scanned: usize, charge_zero: bool) -> Result<(), RegexLimit> {
    let steps = u64::try_from(scanned / SCAN_BYTES_PER_STEP).unwrap_or(u64::MAX);
    let steps = if charge_zero { steps.max(1) } else { steps };
    if steps != 0 {
        charge_step(budget, steps)?;
    }
    Ok(())
}

/// Bounded forward search for `needle` in `hay[from..]`, charging scan work to `budget`.
fn find_next_literal(
    hay: &[u8],
    from: usize,
    needle: &[u8],
    budget: &mut u64,
) -> Result<Option<usize>, RegexLimit> {
    let Some(tail) = hay.get(from..) else {
        return Ok(None);
    };
    if tail.len() < needle.len() {
        charge_step(budget, 1)?;
        return Ok(None);
    }
    let cap = max_scan_bytes(*budget);
    if cap == 0 {
        return Err(RegexLimit);
    }
    let window_len = cap.min(tail.len());
    let window = tail.get(..window_len).unwrap_or(tail);
    if let Some(rel) = window.find(needle) {
        charge_scan(budget, rel, false)?;
        return Ok(Some(from + rel));
    }
    if window_len < tail.len() {
        *budget = 0;
        return Err(RegexLimit);
    }
    charge_scan(budget, tail.len(), true)?;
    Ok(None)
}

/// Bounded reverse search for `needle` in `hay[search_start..search_end]`, charging scan work
/// to `budget`.
fn find_last_literal(
    hay: &[u8],
    search_start: usize,
    search_end: usize,
    needle: &[u8],
    budget: &mut u64,
) -> Result<Option<usize>, RegexLimit> {
    if search_end < search_start.saturating_add(needle.len()) {
        charge_step(budget, 1)?;
        return Ok(None);
    }
    let cap = max_scan_bytes(*budget);
    if cap == 0 {
        return Err(RegexLimit);
    }
    let window_start = search_end.saturating_sub(cap).max(search_start);
    let Some(window) = hay.get(window_start..search_end) else {
        return Ok(None);
    };
    if let Some(rel) = window.rfind(needle) {
        let found = window_start + rel;
        let scanned = search_end.saturating_sub(found);
        charge_scan(budget, scanned, true)?;
        return Ok(Some(found));
    }
    if window_start > search_start {
        *budget = 0;
        return Err(RegexLimit);
    }
    charge_scan(budget, search_end.saturating_sub(search_start), true)?;
    Ok(None)
}

/// Sentinel entry for an unpopulated [`Scratch::class_stops`] slot (`from <= pos && pos <= stop`
/// is always `false`).
const UNSET_CLASS_STOP: (usize, usize) = (usize::MAX, 0);

#[derive(Default)]
pub(crate) struct Scratch {
    choices: Vec<Choice>,
    changes: Vec<(usize, Span)>,
    /// Per-`find` dense-indexed memoization for [`Instruction::GreedyClassDisjoint`]:
    /// `class_stops[slot] = (from, stop)`. Valid for the current `(compiled, hay)` pair;
    /// resized to `compiled.num_disjoint_slots` at the start of every `find()`.
    class_stops: Vec<(usize, usize)>,
}

impl Scratch {
    fn reset_class_stops(&mut self, slots: usize) {
        self.class_stops.clear();
        self.class_stops.resize(slots, UNSET_CLASS_STOP);
    }

    /// Keep thread-local scratch capacity bounded after unusually large backtracks.
    pub(crate) fn trim(&mut self) {
        self.choices.clear();
        self.changes.clear();
        self.class_stops.clear();
        if self.choices.capacity() > 4096 {
            self.choices.shrink_to(1024);
        }
        if self.changes.capacity() > 4096 {
            self.changes.shrink_to(1024);
        }
        if self.class_stops.capacity() > 64 {
            self.class_stops.shrink_to(16);
        }
    }
}

enum Choice {
    Branch {
        pc: usize,
        pos: usize,
        changes: usize,
    },
    AnyUntilLiteral {
        after_pc: usize,
        literal_pc: usize,
        search_start: usize,
        search_end: usize,
        changes: usize,
    },
}

struct Vm<'a> {
    program: &'a [Instruction],
    hay: &'a [u8],
    bol: usize,
    skip_empty_at: Option<usize>,
    required_hint: Option<(&'a [u8], usize)>,
    budget: &'a mut u64,
    scratch: &'a mut Scratch,
}

impl Vm<'_> {
    fn run(&mut self, start: usize) -> Result<Option<Captures>, RegexLimit> {
        self.scratch.choices.clear();
        self.scratch.changes.clear();
        let mut groups = [None; MAX_CAPTURE_SLOTS];
        let mut pc = 0;
        let mut pos = start;
        while let Some(instruction) = self.program.get(pc) {
            self.step()?;
            pc += 1;
            match *instruction {
                Instruction::Literal(ref bytes) => {
                    if self.literal_matches(pos, bytes)? {
                        pos += bytes.len();
                        continue;
                    }
                }
                Instruction::Class(ref class) => {
                    if self.hay.get(pos).is_some_and(|&byte| class.matches(byte)) {
                        pos += 1;
                        continue;
                    }
                }
                Instruction::Any if pos < self.hay.len() => {
                    pos += 1;
                    continue;
                }
                Instruction::GreedyAnyUntilLiteral {
                    min,
                    after_pc,
                    literal_pc,
                } => {
                    if let Some(Instruction::Literal(lit)) = self.program.get(literal_pc)
                        && let Some(search_start) = pos.checked_add(min)
                    {
                        let search_end = match self.required_hint {
                            Some((hint_lit, last_pos)) if hint_lit == lit.as_ref() => {
                                last_pos.saturating_add(lit.len()).min(self.hay.len())
                            }
                            _ => self.hay.len(),
                        };
                        if let Some(found) =
                            find_last_literal(self.hay, search_start, search_end, lit, self.budget)?
                        {
                            let next_end = found.saturating_add(lit.len().saturating_sub(1));
                            if found > search_start
                                && next_end >= search_start.saturating_add(lit.len())
                            {
                                self.scratch.choices.push(Choice::AnyUntilLiteral {
                                    after_pc,
                                    literal_pc,
                                    search_start,
                                    search_end: next_end,
                                    changes: self.scratch.changes.len(),
                                });
                            }
                            pc = after_pc;
                            pos = found;
                            continue;
                        }
                    }
                }
                Instruction::GreedyAnyToEnd { min, after_pc } => {
                    if let Some(min_end) = pos.checked_add(min)
                        && min_end <= self.hay.len()
                    {
                        let skipped = self.hay.len().saturating_sub(pos);
                        charge_scan(self.budget, skipped, false)?;
                        pc = after_pc;
                        pos = self.hay.len();
                        continue;
                    }
                }
                Instruction::GreedyClassDisjoint {
                    min,
                    after_pc,
                    slot,
                    stop_scanner,
                } => {
                    let stop = self.find_class_stop(slot, pos, stop_scanner)?;
                    if stop.saturating_sub(pos) >= min {
                        pc = after_pc;
                        pos = stop;
                        continue;
                    }
                }
                Instruction::Start if pos == self.bol => continue,
                Instruction::End if pos == self.hay.len() => continue,
                Instruction::Open(slot) => {
                    self.capture(&mut groups, slot, (pos, pos));
                    continue;
                }
                Instruction::Close(slot) => {
                    if let Some(Some((open, _))) = groups.get(slot).copied() {
                        self.capture(&mut groups, slot, (open, pos));
                    }
                    continue;
                }
                Instruction::Split(alternative) => {
                    // Try the next instruction first. Save the other path for backtracking.
                    self.scratch.choices.push(Choice::Branch {
                        pc: alternative,
                        pos,
                        changes: self.scratch.changes.len(),
                    });
                    continue;
                }
                Instruction::Jump(target) => {
                    pc = target;
                    continue;
                }
                Instruction::Accept if start != pos || self.skip_empty_at != Some(start) => {
                    if let Some(full_match) = groups.first_mut() {
                        *full_match = Some((start, pos));
                    }
                    return Ok(Some(Captures { groups }));
                }
                Instruction::Any | Instruction::Start | Instruction::End | Instruction::Accept => {}
            }
            if !self.backtrack(&mut groups, &mut pc, &mut pos)? {
                return Ok(None);
            }
        }
        Ok(None)
    }

    fn backtrack(
        &mut self,
        groups: &mut [Span; MAX_CAPTURE_SLOTS],
        pc: &mut usize,
        pos: &mut usize,
    ) -> Result<bool, RegexLimit> {
        while let Some(choice) = self.scratch.choices.pop() {
            match choice {
                Choice::Branch {
                    pc: next_pc,
                    pos: next_pos,
                    changes,
                } => {
                    self.rollback(groups, changes);
                    *pc = next_pc;
                    *pos = next_pos;
                    return Ok(true);
                }
                Choice::AnyUntilLiteral {
                    after_pc,
                    literal_pc,
                    search_start,
                    search_end,
                    changes,
                } => {
                    self.rollback(groups, changes);
                    let Some(Instruction::Literal(lit)) = self.program.get(literal_pc) else {
                        continue;
                    };
                    if let Some(found) =
                        find_last_literal(self.hay, search_start, search_end, lit, self.budget)?
                    {
                        let next_end = found.saturating_add(lit.len().saturating_sub(1));
                        if found > search_start
                            && next_end >= search_start.saturating_add(lit.len())
                        {
                            self.scratch.choices.push(Choice::AnyUntilLiteral {
                                after_pc,
                                literal_pc,
                                search_start,
                                search_end: next_end,
                                changes,
                            });
                        }
                        *pc = after_pc;
                        *pos = found;
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn rollback(&mut self, groups: &mut [Span; MAX_CAPTURE_SLOTS], changes: usize) {
        for (slot, old) in self.scratch.changes.drain(changes..).rev() {
            if let Some(capture) = groups.get_mut(slot) {
                *capture = old;
            }
        }
    }

    fn capture(
        &mut self,
        groups: &mut [Span; MAX_CAPTURE_SLOTS],
        slot: usize,
        span: (usize, usize),
    ) {
        if let Some(capture) = groups.get_mut(slot) {
            // Save only changes that a pending alternative can undo.
            if !self.scratch.choices.is_empty() {
                self.scratch.changes.push((slot, *capture));
            }
            *capture = Some(span);
        }
    }

    fn literal_matches(&mut self, pos: usize, bytes: &[u8]) -> Result<bool, RegexLimit> {
        let Some(input) = self.hay.get(pos..).and_then(|rest| rest.get(..bytes.len())) else {
            return Ok(false);
        };
        for (index, (actual, expected)) in input.iter().zip(bytes).enumerate() {
            // The instruction already accounts for the first byte.
            if index != 0 {
                self.step()?;
            }
            if actual != expected {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn find_class_stop(
        &mut self,
        slot: usize,
        pos: usize,
        stop_scanner: ByteSetScanner,
    ) -> Result<usize, RegexLimit> {
        if let Some(&(from, stop)) = self.scratch.class_stops.get(slot)
            && from <= pos
            && pos <= stop
        {
            return Ok(stop);
        }
        let tail = self.hay.get(pos..).unwrap_or_default();
        if tail.is_empty() {
            return Ok(pos);
        }
        let cap = max_scan_bytes(*self.budget);
        if cap == 0 {
            return Err(RegexLimit);
        }
        let window_len = cap.min(tail.len());
        let window = tail.get(..window_len).unwrap_or(tail);
        let stop = if let Some(rel) = stop_scanner.find_in(window) {
            charge_scan(self.budget, rel, false)?;
            pos + rel
        } else {
            if window_len < tail.len() {
                *self.budget = 0;
                return Err(RegexLimit);
            }
            charge_scan(self.budget, tail.len(), false)?;
            self.hay.len()
        };
        if let Some(entry) = self.scratch.class_stops.get_mut(slot) {
            *entry = (pos, stop);
        }
        Ok(stop)
    }

    fn step(&mut self) -> Result<(), RegexLimit> {
        charge_step(self.budget, 1)
    }
}
