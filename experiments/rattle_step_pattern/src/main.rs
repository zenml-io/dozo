//! Kura's `step_pattern` bitset NFA matcher (`kura-engine/src/step_pattern.rs`), lifted out to try
//! in Rattle's Rust dialect.
//! Changes from Kura's text: serde glue and `SpanView`/`LoadedRun` adapters removed, `KuraError`
//! replaced by a local enum, and `SpanPredicate` replaced by a compact `Pred(u32)` bit index into
//! `StepRow.mask` (what `CompiledStepPattern::rows` evaluates predicates down to). `main` runs a
//! differential check against Kura's own exponential brute-force `brute_rec` reference matcher.

use std::collections::HashMap;

#[derive(Debug)]
pub enum KuraError {
    InvalidInput(String),
}
type Result<T> = std::result::Result<T, KuraError>;

/// Stand-in for `SpanPredicate`: matches a `StepRow` whose `mask` has bit `self.0` set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pred(pub u32);

pub const MAX_STEP_PATTERN_ELEMENTS: usize = 32;
pub const MAX_STEP_PATTERN_ABSENT: usize = 16;
pub const MAX_STEP_PATTERN_NODES: usize = 512;

#[derive(Clone, Debug, Default)]
pub struct StepPattern {
    pub sequence: Vec<StepElement>,
    pub anchor_start: bool,
    pub anchor_end: bool,
    pub absent: Vec<AbsentRule>,
}

#[derive(Clone, Debug, Default)]
pub struct StepElement {
    pub step: Option<Pred>,
    pub gap: Option<GapSpec>,
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub or_more: bool,
    pub same_tool_as_prev: bool,
    pub same_input_as_prev: bool,
    pub repeat_same_tool: bool,
    pub repeat_same_input: bool,
}

#[derive(Clone, Debug, Default)]
pub struct GapSpec {
    pub min_steps: u32,
    pub max_steps: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct AbsentRule {
    pub step: Pred,
    pub after: Option<usize>,
    pub before: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackRef {
    None,
    Adjacent,
    AcrossGap(usize),
}

#[derive(Clone, Debug)]
struct El {
    pred_bit: Option<u32>,
    min: usize,
    cap: usize,
    unbounded: bool,
    forbid: u64,
    back_ref: BackRef,
    ref_tool: bool,
    ref_input: bool,
    rep_tool: bool,
    rep_input: bool,
    base: usize,
    user: Option<usize>,
}

#[derive(Clone, Debug)]
struct GapRef {
    gap_boundary: usize,
    gap_min: usize,
    gap_max: Option<usize>,
    gap_forbid: u64,
    ref_tool: bool,
    ref_input: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StepRow {
    pub mask: u64,
    pub tool: u32,
    pub io: u64,
}

#[derive(Debug)]
pub struct CompiledStepPattern {
    els: Vec<El>,
    gap_refs: Vec<GapRef>,
    node_info: Vec<(usize, usize)>,
    final_node: usize,
    words: usize,
    sticky_accept: bool,
}

fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(KuraError::InvalidInput(format!("step_pattern: {}", msg.into())))
}

#[inline]
fn bit(set: &[u64], i: usize) -> bool {
    set[i >> 6] >> (i & 63) & 1 == 1
}

#[inline]
fn set_bit(set: &mut [u64], i: usize) {
    set[i >> 6] |= 1u64 << (i & 63);
}

impl CompiledStepPattern {
    pub fn compile(p: &StepPattern) -> Result<Self> {
        let n = p.sequence.len();
        if n == 0 {
            return invalid("sequence must contain at least one element");
        }
        if n > MAX_STEP_PATTERN_ELEMENTS {
            return invalid(format!("sequence has {n} elements (max {MAX_STEP_PATTERN_ELEMENTS})"));
        }
        if p.absent.len() > MAX_STEP_PATTERN_ABSENT {
            return invalid(format!(
                "{} absent rules (max {MAX_STEP_PATTERN_ABSENT})",
                p.absent.len()
            ));
        }
        for (r, rule) in p.absent.iter().enumerate() {
            if rule.step.0 >= 64 {
                return invalid(format!("absent[{r}]: predicate bit out of range"));
            }
            if rule.after.is_some_and(|a| a >= n) || rule.before.is_some_and(|b| b >= n) {
                return invalid(format!("absent[{r}]: after/before must index sequence (0..{n})"));
            }
            if let (Some(a), Some(b)) = (rule.after, rule.before) {
                if a >= b {
                    return invalid(format!("absent[{r}]: after ({a}) must be < before ({b})"));
                }
            }
        }

        let mut els: Vec<El> = Vec::new();
        let mut gap_refs: Vec<GapRef> = Vec::new();
        let implicit_gap = || El {
            pred_bit: None,
            min: 0,
            cap: 1,
            unbounded: true,
            forbid: 0,
            back_ref: BackRef::None,
            ref_tool: false,
            ref_input: false,
            rep_tool: false,
            rep_input: false,
            base: 0,
            user: None,
        };
        if !p.anchor_start {
            els.push(implicit_gap());
        }
        let lead = els.len();
        for (i, e) in p.sequence.iter().enumerate() {
            let mut el = implicit_gap();
            el.user = Some(i);
            match (&e.step, &e.gap) {
                (Some(_), Some(_)) | (None, None) => {
                    return invalid(format!("sequence[{i}] must set exactly one of 'step' or 'gap'"));
                }
                (None, Some(g)) => {
                    if e.min.is_some()
                        || e.max.is_some()
                        || e.or_more
                        || e.same_tool_as_prev
                        || e.same_input_as_prev
                        || e.repeat_same_tool
                        || e.repeat_same_input
                    {
                        return invalid(format!(
                            "sequence[{i}]: a gap only takes gap.min_steps / gap.max_steps"
                        ));
                    }
                    if i > 0 && p.sequence[i - 1].gap.is_some() {
                        return invalid(format!("sequence[{i}]: merge consecutive gaps into one"));
                    }
                    el.min = g.min_steps as usize;
                    match g.max_steps {
                        Some(mx) if (mx as usize) < el.min => {
                            return invalid(format!("sequence[{i}]: gap.max_steps < gap.min_steps"));
                        }
                        Some(mx) => {
                            el.cap = mx as usize;
                            el.unbounded = false;
                        }
                        None => el.cap = el.min.max(1),
                    }
                }
                (Some(pred), None) => {
                    if pred.0 >= 64 {
                        return invalid(format!("sequence[{i}]: predicate bit out of range"));
                    }
                    el.pred_bit = Some(pred.0);
                    el.min = e.min.unwrap_or(1) as usize;
                    el.unbounded = e.or_more;
                    if e.or_more {
                        if e.max.is_some() {
                            return invalid(format!("sequence[{i}]: set either 'max' or 'or_more'"));
                        }
                        el.cap = el.min.max(1);
                    } else {
                        el.cap = e.max.map_or(el.min.max(1), |m| m as usize);
                        if el.cap == 0 || el.cap < el.min {
                            return invalid(format!("sequence[{i}]: max must be >= 1 and >= min"));
                        }
                    }
                    el.rep_tool = e.repeat_same_tool;
                    el.rep_input = e.repeat_same_input;
                    el.ref_tool = e.same_tool_as_prev;
                    el.ref_input = e.same_input_as_prev;
                    if el.ref_tool || el.ref_input {
                        let is_target = |j: usize| {
                            p.sequence[j].step.is_some() && p.sequence[j].min.unwrap_or(1) >= 1
                        };
                        let via_gap = i >= 2 && p.sequence[i - 1].gap.is_some() && is_target(i - 2);
                        if i >= 1 && is_target(i - 1) {
                            el.back_ref = BackRef::Adjacent;
                        } else if via_gap {
                            el.back_ref = BackRef::AcrossGap(usize::MAX);
                        } else {
                            return invalid(format!(
                                "sequence[{i}]: same_*_as_prev needs a preceding step element with min >= 1 (at most one gap in between)"
                            ));
                        }
                    }
                }
            }
            els.push(el);
        }
        if !p.anchor_end {
            els.push(implicit_gap());
        }

        for rule in &p.absent {
            let bit_idx = rule.step.0;
            for (x, el) in els.iter_mut().enumerate() {
                let after_ok = rule.after.is_none_or(|a| x > a + lead);
                let before_ok = rule.before.is_none_or(|b| x < b + lead);
                if after_ok && before_ok {
                    el.forbid |= 1u64 << bit_idx;
                }
            }
        }

        let mut next_base = 0usize;
        let mut node_info = Vec::new();
        for (x, el) in els.iter_mut().enumerate() {
            el.base = next_base;
            next_base = next_base.saturating_add(el.cap.saturating_add(1));
            if next_base > MAX_STEP_PATTERN_NODES {
                return invalid(format!(
                    "pattern expands to more than {MAX_STEP_PATTERN_NODES} states; lower min/max/max_steps bounds"
                ));
            }
            node_info.extend((0..=el.cap).map(|k| (x, k)));
        }
        let final_node = next_base;
        node_info.push((els.len(), 0));

        for x in 0..els.len() {
            if els[x].back_ref == BackRef::AcrossGap(usize::MAX) {
                let gap = &els[x - 1];
                let gr = GapRef {
                    gap_boundary: gap.base,
                    gap_min: gap.min,
                    gap_max: (!gap.unbounded).then_some(gap.cap),
                    gap_forbid: gap.forbid,
                    ref_tool: els[x].ref_tool,
                    ref_input: els[x].ref_input,
                };
                els[x].back_ref = BackRef::AcrossGap(gap_refs.len());
                gap_refs.push(gr);
            }
        }

        let sticky_accept = !p.anchor_end && els.last().is_some_and(|t| t.forbid == 0);
        Ok(Self {
            els,
            gap_refs,
            node_info,
            final_node,
            words: (final_node + 64) / 64,
            sticky_accept,
        })
    }

    pub fn is_match(&self, rows: &[StepRow]) -> bool {
        self.simulate(rows, rows.len(), None).is_some()
    }

    pub fn match_rows(&self, rows: &[StepRow]) -> Option<Vec<(usize, usize)>> {
        let end = self.simulate(rows, rows.len(), None)?;
        let mut hist = Vec::with_capacity((end + 1) * self.words);
        self.simulate(rows, end, Some(&mut hist))?;
        Some(self.backtrack(rows, end, &hist))
    }

    #[inline]
    fn key(rows: &[StepRow], i: usize, tool: bool, input: bool) -> Option<(u32, u64)> {
        let r = &rows[i];
        if (tool && r.tool == 0) || (input && r.io == 0) {
            return None;
        }
        Some((if tool { r.tool } else { 0 }, if input { r.io } else { 0 }))
    }

    #[inline]
    fn same(rows: &[StepRow], i: usize, j: usize, tool: bool, input: bool) -> bool {
        let k = Self::key(rows, i, tool, input);
        k.is_some() && k == Self::key(rows, j, tool, input)
    }

    #[inline]
    fn consumable(el: &El, row: &StepRow) -> bool {
        el.pred_bit.is_none_or(|b| row.mask >> b & 1 == 1) && row.mask & el.forbid == 0
    }

    fn close(&self, set: &mut [u64]) {
        for (x, el) in self.els.iter().enumerate() {
            let done = (el.min == 0 && bit(set, el.base))
                || (el.min.max(1)..=el.cap).any(|k| bit(set, el.base + k));
            if done {
                let next = self.els.get(x + 1).map_or(self.final_node, |n| n.base);
                set_bit(set, next);
            }
        }
    }

    fn simulate(&self, rows: &[StepRow], limit: usize, mut hist: Option<&mut Vec<u64>>) -> Option<usize> {
        let w = self.words;
        let mut cur = vec![0u64; w];
        let mut next = vec![0u64; w];
        set_bit(&mut cur, 0);
        self.close(&mut cur);
        if let Some(h) = hist.as_deref_mut() {
            h.extend_from_slice(&cur);
        }
        let mut feasible: Vec<Vec<bool>> = self.gap_refs.iter().map(|_| vec![false; limit]).collect();
        let mut latest: Vec<HashMap<(u32, u64), usize>> = self.gap_refs.iter().map(|_| HashMap::new()).collect();
        let mut last_forbidden: Vec<Option<usize>> = vec![None; self.gap_refs.len()];

        for i in 0..limit {
            if self.sticky_accept && bit(&cur, self.final_node) {
                return Some(i);
            }
            for (r, gr) in self.gap_refs.iter().enumerate() {
                if let Some(p) = i.checked_sub(1 + gr.gap_min) {
                    if feasible[r][p] {
                        if let Some(k) = Self::key(rows, p, gr.ref_tool, gr.ref_input) {
                            latest[r].insert(k, p);
                        }
                    }
                }
            }
            next.iter_mut().for_each(|x| *x = 0);
            let row = &rows[i];
            let mut any = false;
            for (wi, &word) in cur.iter().enumerate() {
                let mut bits = word;
                while bits != 0 {
                    let node = wi * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let (x, k) = self.node_info[node];
                    let Some(el) = self.els.get(x) else { continue };
                    if !Self::consumable(el, row) {
                        continue;
                    }
                    let target = if k == 0 {
                        let ok = el.cap >= 1
                            && match el.back_ref {
                                BackRef::None => true,
                                BackRef::Adjacent => i >= 1 && Self::same(rows, i, i - 1, el.ref_tool, el.ref_input),
                                BackRef::AcrossGap(r) => {
                                    let gr = &self.gap_refs[r];
                                    Self::key(rows, i, gr.ref_tool, gr.ref_input)
                                        .and_then(|key| latest[r].get(&key).copied())
                                        .is_some_and(|p| {
                                            last_forbidden[r].is_none_or(|f| p >= f)
                                                && gr.gap_max.is_none_or(|mx| i - 1 - p <= mx)
                                        })
                                }
                            };
                        ok.then_some(el.base + 1)
                    } else if (el.rep_tool || el.rep_input) && !Self::same(rows, i, i - 1, el.rep_tool, el.rep_input) {
                        None
                    } else if k < el.cap {
                        Some(node + 1)
                    } else {
                        el.unbounded.then_some(node)
                    };
                    if let Some(t) = target {
                        set_bit(&mut next, t);
                        any = true;
                    }
                }
            }
            if !any {
                return None;
            }
            self.close(&mut next);
            for (r, gr) in self.gap_refs.iter().enumerate() {
                feasible[r][i] = bit(&next, gr.gap_boundary);
                if row.mask & gr.gap_forbid != 0 {
                    last_forbidden[r] = Some(i);
                }
            }
            std::mem::swap(&mut cur, &mut next);
            if let Some(h) = hist.as_deref_mut() {
                h.extend_from_slice(&cur);
            }
        }
        bit(&cur, self.final_node).then_some(limit)
    }

    fn backtrack(&self, rows: &[StepRow], end: usize, hist: &[u64]) -> Vec<(usize, usize)> {
        let w = self.words;
        let at = |t: usize, node: usize| bit(&hist[t * w..(t + 1) * w], node);
        let mut out = Vec::new();
        let (mut node, mut t) = (self.final_node, end);
        loop {
            let (x, k) = self.node_info[node];
            if k == 0 {
                if x == 0 {
                    break;
                }
                let prev = &self.els[x - 1];
                node = (prev.min.max(1)..=prev.cap)
                    .map(|k| prev.base + k)
                    .find(|&n| at(t, n))
                    .unwrap_or(prev.base);
                continue;
            }
            let el = &self.els[x];
            let i = t - 1;
            if let Some(u) = el.user.filter(|_| el.pred_bit.is_some()) {
                out.push((u, i));
            }
            let rep_ok = !(el.rep_tool || el.rep_input)
                || (i >= 1 && Self::same(rows, i, i - 1, el.rep_tool, el.rep_input));
            if k > 1 || (el.unbounded && k == el.cap && rep_ok && at(i, node)) {
                if !(el.unbounded && k == el.cap && rep_ok && at(i, node)) {
                    node -= 1;
                }
                t = i;
                continue;
            }
            if let BackRef::AcrossGap(r) = el.back_ref {
                let gr = &self.gap_refs[r];
                let key = Self::key(rows, i, gr.ref_tool, gr.ref_input);
                let mut p = i - 1 - gr.gap_min;
                while !(at(p + 1, gr.gap_boundary) && Self::key(rows, p, gr.ref_tool, gr.ref_input) == key) {
                    p -= 1;
                }
                node = gr.gap_boundary;
                t = p + 1;
            } else {
                node = el.base;
                t = i;
            }
        }
        out.reverse();
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Independent exponential brute-force reference matcher + deterministic self-check harness
// ---------------------------------------------------------------------------------------------

fn same_row(a: &StepRow, b: &StepRow, tool: bool, input: bool) -> bool {
    (!tool || (a.tool != 0 && a.tool == b.tool)) && (!input || (a.io != 0 && a.io == b.io))
}

fn forbidden(p: &StepPattern, el: isize, row: &StepRow) -> bool {
    p.absent.iter().any(|r| {
        r.after.is_none_or(|a| el > a as isize)
            && r.before.is_none_or(|b| el < b as isize)
            && (row.mask >> r.step.0 & 1 == 1)
    })
}

fn brute_rec(
    p: &StepPattern,
    rows: &[StepRow],
    el: usize,
    pos: usize,
    prev: Option<usize>,
    fixed: Option<&[(usize, usize)]>,
) -> bool {
    let n = rows.len();
    if el == p.sequence.len() {
        return if p.anchor_end {
            pos == n
        } else {
            (pos..n).all(|i| !forbidden(p, el as isize, &rows[i]))
        };
    }
    let e = &p.sequence[el];
    if let Some(g) = &e.gap {
        let max = g.max_steps.map_or(n - pos, |m| (m as usize).min(n - pos));
        for c in g.min_steps as usize..=max {
            if (pos..pos + c).any(|i| forbidden(p, el as isize, &rows[i])) {
                break;
            }
            if brute_rec(p, rows, el + 1, pos + c, prev, fixed) {
                return true;
            }
        }
        return false;
    }
    let pred = e.step.unwrap();
    let min = e.min.unwrap_or(1) as usize;
    let max = if e.or_more { n } else { e.max.map_or(min.max(1), |m| m as usize) }.min(n - pos);
    for c in 0..=max {
        if c >= 1 {
            let i = pos + c - 1;
            let mut ok = (rows[i].mask >> pred.0 & 1 == 1) && !forbidden(p, el as isize, &rows[i]);
            if c == 1 && (e.same_tool_as_prev || e.same_input_as_prev) {
                ok &= prev.is_some_and(|q| {
                    same_row(&rows[q], &rows[i], e.same_tool_as_prev, e.same_input_as_prev)
                });
            }
            if c >= 2 && (e.repeat_same_tool || e.repeat_same_input) {
                ok &= same_row(&rows[i - 1], &rows[i], e.repeat_same_tool, e.repeat_same_input);
            }
            if !ok {
                break;
            }
        }
        if c < min {
            continue;
        }
        if let Some(f) = fixed {
            let want: Vec<usize> = f.iter().filter(|(x, _)| *x == el).map(|&(_, r)| r).collect();
            let got: Vec<usize> = (pos..pos + c).collect();
            if want != got {
                continue;
            }
        }
        let next_prev = if c > 0 { Some(pos + c - 1) } else { prev };
        if brute_rec(p, rows, el + 1, pos + c, next_prev, fixed) {
            return true;
        }
    }
    false
}

fn brute(p: &StepPattern, rows: &[StepRow], fixed: Option<&[(usize, usize)]>) -> bool {
    let max_start = if p.anchor_start { 0 } else { rows.len() };
    for s in 0..=max_start {
        if (0..s).any(|i| forbidden(p, -1, &rows[i])) {
            break;
        }
        if brute_rec(p, rows, 0, s, None, fixed) {
            return true;
        }
    }
    false
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn bound(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

fn step_el(bit: u32) -> StepElement {
    StepElement { step: Some(Pred(bit)), ..Default::default() }
}

fn gap_el(min_steps: u32, max_steps: Option<u32>) -> StepElement {
    StepElement { gap: Some(GapSpec { min_steps, max_steps }), ..Default::default() }
}

fn main() {
    // 1. Differential test: 400 random traces x patterns against brute_rec, checking both
    //    match/non-match agreement and that every reconstructed witness is accepted by brute_rec.
    let mut rng = Rng(0x5eed_cafe_1234_5678);
    let mut checked = 0usize;
    let mut matched = 0usize;
    let mut disagreements = 0usize;
    let mut bad_witnesses = 0usize;

    for _ in 0..400 {
        let n_rows = rng.bound(9);
        let mut rows = Vec::with_capacity(n_rows);
        for _ in 0..n_rows {
            rows.push(StepRow {
                mask: rng.next() & 0b1111,
                tool: (rng.bound(4)) as u32,
                io: (rng.bound(3)) as u64,
            });
        }
        let n_els = 1 + rng.bound(4);
        let mut seq: Vec<StepElement> = Vec::new();
        for _ in 0..n_els {
            let prev_is_gap = seq.last().is_some_and(|e| e.gap.is_some());
            if !prev_is_gap && rng.bound(4) == 0 {
                let mn = rng.bound(3) as u32;
                let mx = match rng.bound(3) {
                    0 => None,
                    1 => Some(mn),
                    _ => Some(mn + rng.bound(3) as u32),
                };
                seq.push(gap_el(mn, mx));
            } else {
                let mut e = step_el(rng.bound(4) as u32);
                let mn = rng.bound(3) as u32;
                e.min = Some(mn);
                match rng.bound(3) {
                    0 => e.or_more = true,
                    1 => e.max = Some(mn.max(1)),
                    _ => e.max = Some(mn.max(1) + rng.bound(2) as u32),
                }
                e.repeat_same_tool = rng.bound(4) == 0;
                e.repeat_same_input = rng.bound(5) == 0;
                let len = seq.len();
                let is_target = |j: usize| seq[j].step.is_some() && seq[j].min.unwrap_or(1) >= 1;
                let can_ref = (len >= 1 && is_target(len - 1))
                    || (len >= 2 && seq[len - 1].gap.is_some() && is_target(len - 2));
                if can_ref && rng.bound(3) == 0 {
                    e.same_tool_as_prev = rng.bound(2) == 0;
                    e.same_input_as_prev = !e.same_tool_as_prev || rng.bound(2) == 0;
                }
                seq.push(e);
            }
        }
        let mut absent = Vec::new();
        if rng.bound(2) == 0 {
            let a = if rng.bound(2) == 0 { Some(rng.bound(seq.len())) } else { None };
            let b = if rng.bound(2) == 0 { Some(rng.bound(seq.len())) } else { None };
            if a.zip(b).is_none_or(|(x, y)| x < y) {
                absent.push(AbsentRule { step: Pred(rng.bound(4) as u32), after: a, before: b });
            }
        }
        let pat = StepPattern {
            sequence: seq,
            anchor_start: rng.bound(2) == 0,
            anchor_end: rng.bound(2) == 0,
            absent,
        };
        let c = CompiledStepPattern::compile(&pat).unwrap();
        let m = c.is_match(&rows);
        let b = brute(&pat, &rows, None);
        checked += 1;
        if m != b {
            disagreements += 1;
        }
        let witness = c.match_rows(&rows);
        if witness.is_some() != m {
            disagreements += 1;
        }
        if let Some(w) = witness {
            matched += 1;
            if !brute(&pat, &rows, Some(&w)) {
                bad_witnesses += 1;
            }
        }
    }
    println!("differential: checked={checked} matched={matched} disagreements={disagreements} bad_witnesses={bad_witnesses}");

    // 2. Across-gap back-ref with forbidden step inside gap.
    let pat_gap_ref = StepPattern {
        sequence: vec![
            step_el(0),
            gap_el(1, Some(3)),
            StepElement { step: Some(Pred(1)), same_tool_as_prev: true, ..Default::default() },
        ],
        absent: vec![AbsentRule { step: Pred(2), after: Some(0), before: Some(2) }],
        ..Default::default()
    };
    let c_gap = CompiledStepPattern::compile(&pat_gap_ref).unwrap();
    let ok_rows = [
        StepRow { mask: 1, tool: 7, io: 1 },
        StepRow { mask: 0, tool: 9, io: 2 },
        StepRow { mask: 2, tool: 7, io: 3 },
    ];
    let bad_rows = [
        StepRow { mask: 1, tool: 7, io: 1 },
        StepRow { mask: 4, tool: 9, io: 2 },
        StepRow { mask: 2, tool: 7, io: 3 },
    ];
    println!(
        "across_gap_ref: clean={} forbidden_blocked={}",
        c_gap.match_rows(&ok_rows) == Some(vec![(0, 0), (2, 2)]),
        c_gap.is_match(&bad_rows) == false
    );

    // 3. Compilation validation errors.
    let empty_err = CompiledStepPattern::compile(&StepPattern::default()).is_err();
    let consec_gap = CompiledStepPattern::compile(&StepPattern {
        sequence: vec![gap_el(0, None), gap_el(0, None)],
        ..Default::default()
    })
    .is_err();
    let too_many_states = CompiledStepPattern::compile(&StepPattern {
        sequence: vec![StepElement { step: Some(Pred(0)), min: Some(600), max: Some(600), ..Default::default() }],
        ..Default::default()
    })
    .is_err();
    println!("compile_rejects: empty={empty_err} consec_gap={consec_gap} too_many_states={too_many_states}");
}
