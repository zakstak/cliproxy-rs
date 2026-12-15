//! Line diffs for reviewing configuration edits: a shortest edit script (Myers), the
//! changed places with context, and a three-way merge that puts the user's changes on top
//! of a newer server copy where they do not touch the server's own changes. Drafts keep
//! every earlier text the user typed as a numbered version until it is removed or written.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Line {
    Same { text: String, a: usize, b: usize },
    Removed { text: String, a: usize },
    Added { text: String, b: usize },
}

impl Line {
    pub(crate) fn text(&self) -> &str {
        match self {
            Line::Same { text, .. } | Line::Removed { text, .. } | Line::Added { text, .. } => text,
        }
    }
    fn same(&self) -> bool {
        matches!(self, Line::Same { .. })
    }
}

/// Text split into lines; `\r\n` counts as `\n`. A text ending in a line break has no
/// empty last line, and an empty text has no lines.
pub(crate) fn lines(text: &str) -> Vec<String> {
    let t = text.replace("\r\n", "\n");
    if t.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = t.split('\n').map(str::to_owned).collect();
    if t.ends_with('\n') {
        out.pop();
    }
    out
}

/// The text a review compares: JSON is shown indented, so a draft typed compactly differs
/// only where a value differs. Text that is not JSON stays as it is.
pub(crate) fn comparable(text: &str, json: bool) -> String {
    if json && let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        return serde_json::to_string_pretty(&value).unwrap_or_else(|_| text.to_owned());
    }
    text.replace("\r\n", "\n")
}

/// A shortest edit script from `a` to `b`.
pub(crate) fn diff_lines(a: &[String], b: &[String]) -> Vec<Line> {
    let mut start = 0;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let (mut end_a, mut end_b) = (a.len(), b.len());
    while end_a > start && end_b > start && a[end_a - 1] == b[end_b - 1] {
        end_a -= 1;
        end_b -= 1;
    }
    let mut out: Vec<Line> = (0..start)
        .map(|i| Line::Same {
            text: a[i].clone(),
            a: i,
            b: i,
        })
        .collect();
    out.extend(middle(a, b, start, end_a, start, end_b));
    for (i, j) in (end_a..a.len()).zip(end_b..) {
        out.push(Line::Same {
            text: a[i].clone(),
            a: i,
            b: j,
        });
    }
    out
}

/// Edits a review computes in full; past it the changed region shows as one replacement.
const MAX_EDITS: isize = 2000;

/// Myers' O((N+M)D) search over `a[a0..a1]` and `b[b0..b1]`, keeping each round to walk
/// back.
fn middle(a: &[String], b: &[String], a0: usize, a1: usize, b0: usize, b1: usize) -> Vec<Line> {
    let (n, m) = (a1 - a0, b1 - b0);
    if n == 0 {
        return (b0..b1)
            .map(|j| Line::Added {
                text: b[j].clone(),
                b: j,
            })
            .collect();
    }
    if m == 0 {
        return (a0..a1)
            .map(|i| Line::Removed {
                text: a[i].clone(),
                a: i,
            })
            .collect();
    }
    let max = n + m;
    let offset = max as isize + 1;
    let at = |k: isize| (offset + k) as usize;
    let mut v = vec![0isize; 2 * max + 3];
    // Each round keeps only the diagonals the walk back reads (`-d-1..=d+1`), so memory
    // grows with D squared, not D times the text.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'search: for d in 0..=(max as isize).min(MAX_EDITS) {
        trace.push(v[at(-d - 1)..=at(d + 1)].to_vec());
        // Round d writes only diagonals of d's parity and reads the other parity, so one
        // array serves every round.
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && v[at(k - 1)] < v[at(k + 1)]) {
                v[at(k + 1)]
            } else {
                v[at(k - 1)] + 1
            };
            let mut y = x - k;
            while (x as usize) < n && (y as usize) < m && a[a0 + x as usize] == b[b0 + y as usize] {
                x += 1;
                y += 1;
            }
            v[at(k)] = x;
            if x as usize >= n && y as usize >= m {
                found = Some(d);
                break 'search;
            }
            k += 2;
        }
    }
    // ponytail: past MAX_EDITS changed lines the review shows the region as replaced
    // whole; use a linear-space Myers (divide and conquer) if huge reviews need detail.
    let Some(found) = found else {
        let mut out: Vec<Line> = (a0..a1)
            .map(|i| Line::Removed {
                text: a[i].clone(),
                a: i,
            })
            .collect();
        out.extend((b0..b1).map(|j| Line::Added {
            text: b[j].clone(),
            b: j,
        }));
        return out;
    };
    let mut rev = Vec::new();
    let (mut x, mut y) = (n as isize, m as isize);
    for d in (1..=found).rev() {
        let before = &trace[d as usize];
        let get = |k: isize| before[(k + d + 1) as usize];
        let k = x - y;
        let down = k == -d || (k != d && get(k - 1) < get(k + 1));
        let pk = if down { k + 1 } else { k - 1 };
        let px = get(pk);
        let py = px - pk;
        while x > px + if down { 0 } else { 1 } && y > py + if down { 1 } else { 0 } {
            x -= 1;
            y -= 1;
            rev.push(Line::Same {
                text: a[a0 + x as usize].clone(),
                a: a0 + x as usize,
                b: b0 + y as usize,
            });
        }
        if down {
            y -= 1;
            rev.push(Line::Added {
                text: b[b0 + y as usize].clone(),
                b: b0 + y as usize,
            });
        } else {
            x -= 1;
            rev.push(Line::Removed {
                text: a[a0 + x as usize].clone(),
                a: a0 + x as usize,
            });
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev.push(Line::Same {
            text: a[a0 + x as usize].clone(),
            a: a0 + x as usize,
            b: b0 + y as usize,
        });
    }
    rev.reverse();
    rev
}

/// One changed place with context. Line numbers count from 1.
pub(crate) struct Hunk {
    pub from_line: usize,
    pub to_line: usize,
    pub lines: Vec<Line>,
}

/// The changed places of a diff, each with `context` unchanged lines around it.
pub(crate) fn hunks(diff: &[Line], context: usize) -> Vec<Hunk> {
    let changed: Vec<usize> = diff
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.same())
        .map(|(i, _)| i)
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < changed.len() {
        let first = changed[i];
        let mut last = first;
        while i + 1 < changed.len() && changed[i + 1] - last <= context * 2 + 1 {
            i += 1;
            last = changed[i];
        }
        i += 1;
        let first = first.saturating_sub(context);
        let last = (last + context).min(diff.len() - 1);
        out.push(Hunk {
            from_line: line_in(diff, first, true),
            to_line: line_in(diff, first, false),
            lines: diff[first..=last].to_vec(),
        });
    }
    out
}

fn line_in(diff: &[Line], index: usize, side_a: bool) -> usize {
    for l in &diff[index..] {
        match (l, side_a) {
            (Line::Same { a, .. } | Line::Removed { a, .. }, true) => return a + 1,
            (Line::Same { b, .. } | Line::Added { b, .. }, false) => return b + 1,
            _ => {}
        }
    }
    diff.iter()
        .filter(|l| {
            if side_a {
                !matches!(l, Line::Added { .. })
            } else {
                !matches!(l, Line::Removed { .. })
            }
        })
        .count()
        + 1
}

/// "2 lines added and 1 removed, in 2 places".
pub(crate) fn describe(diff: &[Line]) -> String {
    let added = diff.iter().filter(|l| matches!(l, Line::Added { .. })).count();
    let removed = diff.iter().filter(|l| matches!(l, Line::Removed { .. })).count();
    let places = hunks(diff, 3).len();
    if added == 0 && removed == 0 {
        return "No lines changed".into();
    }
    let n = |k: usize, what: &str| format!("{k} {} {what}", if k == 1 { "line" } else { "lines" });
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(n(added, "added"));
    }
    if removed > 0 {
        parts.push(if added > 0 {
            format!("{removed} removed")
        } else {
            n(removed, "removed")
        });
    }
    let mut out = parts.join(" and ");
    if places > 1 {
        out.push_str(&format!(", in {places} places"));
    }
    out
}

/// `base[from..to]` replaced by `lines`. An insertion has `from == to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub from: usize,
    pub to: usize,
    pub removed: Vec<String>,
    pub lines: Vec<String>,
}

fn changes(diff: &[Line]) -> Vec<Change> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut open: Option<Change> = None;
    for l in diff {
        match l {
            Line::Same { a, .. } => {
                out.extend(open.take());
                at = a + 1;
            }
            Line::Removed { text, a } => {
                let c = open.get_or_insert_with(|| Change {
                    from: at,
                    to: at,
                    removed: vec![],
                    lines: vec![],
                });
                c.removed.push(text.clone());
                c.to = a + 1;
                at = a + 1;
            }
            Line::Added { text, .. } => {
                open.get_or_insert_with(|| Change {
                    from: at,
                    to: at,
                    removed: vec![],
                    lines: vec![],
                })
                .lines
                .push(text.clone());
            }
        }
    }
    out.extend(open);
    out
}

/// A change of the user's that touches a change on the server, so it was not applied.
#[derive(Clone, Debug)]
pub(crate) struct Conflict {
    pub mine: Change,
    pub line: usize,
}

pub(crate) struct Merge {
    pub text: String,
    pub applied: usize,
    pub conflicts: Vec<Conflict>,
}

/// Applies the changes from `base` to `mine` onto `theirs`. A change of mine that
/// overlaps or adjoins one of theirs is not applied and is reported instead, so nothing
/// on the server is overwritten without the user seeing it.
pub(crate) fn merge3(base: &str, mine: &str, theirs: &str) -> Merge {
    let b = lines(base);
    let ours = changes(&diff_lines(&b, &lines(mine)));
    let server = changes(&diff_lines(&b, &lines(theirs)));
    let touch = |x: &Change, y: &Change| x.from <= y.to && y.from <= x.to;
    let mut applied = 0;
    let mut conflicts: Vec<(Change, usize)> = Vec::new();
    let mut take: Vec<(Change, Option<usize>)> =
        server.iter().cloned().enumerate().map(|(i, c)| (c, Some(i))).collect();
    for c in ours {
        if server.contains(&c) {
            applied += 1;
            continue;
        }
        match server.iter().position(|s| touch(s, &c)) {
            Some(first) => conflicts.push((c, first)),
            None => {
                applied += 1;
                take.push((c, None));
            }
        }
    }
    take.sort_by(|x, y| x.0.from.cmp(&y.0.from).then(x.0.to.cmp(&y.0.to)));
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    let mut line_of = std::collections::HashMap::new();
    for (c, server_index) in &take {
        out.extend_from_slice(&b[at.min(b.len())..c.from.min(b.len())]);
        if let Some(i) = server_index {
            line_of.insert(*i, out.len() + 1);
        }
        out.extend(c.lines.iter().cloned());
        at = c.to;
    }
    out.extend_from_slice(&b[at.min(b.len())..]);
    let ends = |t: &str| t.ends_with('\n');
    let eol = if ends(mine) != ends(base) && ends(theirs) == ends(base) {
        ends(mine)
    } else {
        ends(theirs)
    };
    let mut text = out.join("\n");
    if eol && !out.is_empty() {
        text.push('\n');
    }
    Merge {
        text,
        applied,
        conflicts: conflicts
            .into_iter()
            .map(|(mine, first)| Conflict {
                mine,
                line: line_of.get(&first).copied().unwrap_or(1),
            })
            .collect(),
    }
}

/// What the user typed when the server copy changed, and the copy it was based on.
#[derive(Clone, Debug)]
pub(crate) struct Version {
    pub n: usize,
    pub text: String,
    pub base: String,
    pub kept_at: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct Unapplied {
    pub conflict: Conflict,
    pub version: usize,
}

/// An unsaved edit of config.yaml or one config section.
#[derive(Clone, Debug)]
pub(crate) struct Draft {
    pub yaml: bool,
    /// The server copy `text` started from.
    pub base: String,
    pub text: String,
    pub versions: Vec<Version>,
    pub applied: usize,
    pub applied_version: usize,
    pub unapplied: Vec<Unapplied>,
}

impl Draft {
    pub(crate) fn start(yaml: bool, server: String) -> Self {
        Self {
            yaml,
            base: server.clone(),
            text: server,
            versions: vec![],
            applied: 0,
            applied_version: 0,
            unapplied: vec![],
        }
    }
    pub(crate) fn shown(&self, text: &str) -> String {
        comparable(text, !self.yaml)
    }
    /// A digest of the server copy and the text, which a review form carries so that
    /// only the reviewed text can be written.
    pub(crate) fn revision(&self) -> String {
        let mut all = format!("{}\u{0}{}", self.base, self.text);
        for v in &self.versions {
            all.push_str(&format!("\u{0}{}\u{0}{}\u{0}{}", v.n, v.base, v.text));
        }
        super::data::digest_hex(&all)
    }
    /// The draft would change what the server has.
    pub(crate) fn changes_server(&self) -> bool {
        self.shown(&self.text) != self.shown(&self.base)
    }
    /// Typed changes, or kept earlier versions.
    pub(crate) fn unsaved(&self) -> bool {
        self.text != self.base || !self.versions.is_empty()
    }
    /// The server copy changed to `latest`: the current text becomes the next kept
    /// version, and the text continues from `latest` with the user's changes applied where
    /// they do not touch the server's.
    pub(crate) fn reconcile(&mut self, latest: String, now: i64) {
        let m = merge3(&self.shown(&self.base), &self.shown(&self.text), &self.shown(&latest));
        let n = self.applied_version + 1;
        self.versions.push(Version {
            n,
            text: self.text.clone(),
            base: self.base.clone(),
            kept_at: now,
        });
        self.base = latest;
        self.text = m.text;
        self.applied = m.applied;
        self.applied_version = n;
        self.unapplied.extend(
            m.conflicts
                .into_iter()
                .map(|conflict| Unapplied { conflict, version: n }),
        );
    }
    pub(crate) fn drop_version(&mut self, n: usize) {
        self.versions.retain(|v| v.n != n);
        self.unapplied.retain(|u| u.version != n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(d: &[Line]) -> String {
        d.iter()
            .map(|l| match l {
                Line::Same { .. } => '=',
                Line::Removed { .. } => '-',
                Line::Added { .. } => '+',
            })
            .collect()
    }

    #[test]
    fn diff_finds_a_shortest_script_and_numbers_lines() {
        let a = lines("a\nb\nc\nd\n");
        let b = lines("a\nx\nc\nd\ne\n");
        let d = diff_lines(&a, &b);
        assert_eq!(kinds(&d), "=-+==+");
        assert_eq!(describe(&d), "2 lines added and 1 removed");
        let h = hunks(&d, 0);
        assert_eq!((h[0].from_line, h[0].to_line), (2, 2));
        assert_eq!((h[1].from_line, h[1].to_line), (5, 5));
        assert!(lines("").is_empty());
        assert_eq!(describe(&diff_lines(&a, &a)), "No lines changed");
    }

    #[test]
    fn a_huge_rewrite_is_shown_as_one_replacement() {
        let a: Vec<String> = (0..3000).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..3000).map(|i| format!("b{i}")).collect();
        let d = diff_lines(&a, &b);
        assert_eq!(d.len(), 6000);
        assert!(d[..3000].iter().all(|l| matches!(l, Line::Removed { .. })));
        assert!(d[3000..].iter().all(|l| matches!(l, Line::Added { .. })));
        // Small edits in a long file still get the shortest script.
        let mut c = a.clone();
        c[1500] = "changed".into();
        assert_eq!(diff_lines(&a, &c).iter().filter(|l| !l.same()).count(), 2);
    }

    #[test]
    fn merge_applies_separate_changes_and_reports_touching_ones() {
        let base = "a: 1\nb: 2\nc: 3\nd: 4\ne: 5\n";
        let mine = "a: 10\nb: 2\nc: 3\nd: 4\ne: 50\n";
        let theirs = "a: 1\nb: 2\nc: 3\nd: 4\ne: 6\n";
        let m = merge3(base, mine, theirs);
        assert_eq!(m.text, "a: 10\nb: 2\nc: 3\nd: 4\ne: 6\n");
        assert_eq!(m.applied, 1);
        assert_eq!(m.conflicts.len(), 1);
        assert_eq!(m.conflicts[0].mine.lines, ["e: 50"]);
        assert_eq!(m.conflicts[0].line, 5);
    }

    #[test]
    fn reconcile_keeps_versions_until_dropped() {
        let mut d = Draft::start(true, "a: 1\n".into());
        d.text = "a: 2\n".into();
        d.reconcile("a: 3\n".into(), 1);
        assert_eq!(d.versions.len(), 1);
        assert_eq!(d.unapplied.len(), 1);
        assert_eq!(d.text, "a: 3\n");
        assert!(d.unsaved());
        d.drop_version(1);
        assert!(d.unapplied.is_empty());
        assert!(!d.unsaved());
        assert_eq!(comparable("{\"a\":1}", true), "{\n  \"a\": 1\n}");
    }
}
