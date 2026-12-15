//! Charts as inline SVG: bars per time step, a stacked trend and a per-account timeline.
//! Colour means state only (failed, unknown); every chart has a text summary beside it.

use maud::{Html, html};

/// One bar: its label, the count that succeeded and the count that failed; `None` when
/// the server did not report the step (unknown, drawn hatched, never as zero).
pub(crate) struct Step {
    pub label: String,
    pub value: Option<(i64, i64)>,
}

/// Bars over time steps, failed counts stacked on top.
pub(crate) fn bars(steps: &[Step], summary: &str) -> Html {
    let max = steps
        .iter()
        .filter_map(|s| s.value)
        .map(|(a, b)| a + b)
        .max()
        .unwrap_or(0);
    let top = super::fmt::nice_max(max) as f64;
    let empty = max == 0 && steps.iter().all(|s| s.value.is_some());
    let n = steps.len().max(1) as f64;
    let w = 100.0 / n;
    html! {
        figure.chart {
            div.chart-plot {
            svg.bars viewBox="0 0 100 40" preserveAspectRatio="none" role="img" aria-label=(summary) {
                line.axis x1="0" y1="40" x2="100" y2="40" {}
                @for (i, s) in steps.iter().enumerate().filter(|_| !empty) {
                    @let x = i as f64 * w + w * 0.12;
                    @let bw = w * 0.76;
                    @match s.value {
                        None => rect.unknown x=(f(x)) y="0" width=(f(bw)) height="40" { title { (s.label) ": not reported" } },
                        Some((ok, failed)) => {
                            @let h_ok = ok as f64 / top * 40.0;
                            @let h_bad = failed as f64 / top * 40.0;
                            g {
                                title { (s.label) ": " (super::fmt::plural_s(ok + failed, "request")) @if failed > 0 { ", " (failed) " failed" } }
                                rect.hit x=(f(i as f64 * w)) y="0" width=(f(w)) height="40" {}
                                @if ok > 0 { rect.ok x=(f(x)) y=(f(40.0 - h_ok)) width=(f(bw)) height=(f(h_ok)) {} }
                                @if failed > 0 { rect.bad x=(f(x)) y=(f(40.0 - h_ok - h_bad)) width=(f(bw)) height=(f(h_bad)) {} }
                            }
                        }
                    }
                }
            }
            @if empty { p.chart-empty.small.muted { "No requests in this period" } }
            }
            figcaption.chart-axis.small.muted {
                span { (steps.first().map(|s| s.label.as_str()).unwrap_or_default()) }
                @if !empty { span { "peak " (super::fmt::num(max)) } }
                span { (steps.last().map(|s| s.label.as_str()).unwrap_or_default()) }
            }
            details.chart-table {
                summary.small { "Show as table" }
                div.table-wrap { table {
                    caption.sr { (summary) }
                    thead { tr { th scope="col" { "Time" } th.num scope="col" { "Requests" } th.num scope="col" { "Failed" } } }
                    tbody { @for s in steps {
                        tr {
                            th scope="row" { (s.label) }
                            @match s.value {
                                None => { td.num.muted { "unknown" } td.num.muted { "unknown" } },
                                Some((ok, failed)) => { td.num { (super::fmt::num(ok + failed)) } td.num { (super::fmt::num(failed)) } },
                            }
                        }
                    } }
                } }
            }
        }
    }
}

fn f(v: f64) -> String {
    format!("{v:.2}")
}

/// A small trend: a title, its figure, a note and stacked steps (`a` plain, `b` marked).
pub(crate) fn trend(title: &str, value: &str, note: &str, steps: &[(i64, i64)], marked: &str) -> Html {
    let max = steps.iter().map(|(a, b)| a + b).max().unwrap_or(0).max(1) as f64;
    let n = steps.len().max(1) as f64;
    let w = 100.0 / n;
    html! {
        div.trend {
            div.trend-head { span.small.muted { (title) } strong { (value) } }
            svg.spark viewBox="0 0 100 24" preserveAspectRatio="none" role="img" aria-label={ (title) ": " (value) ", " (note) } {
                @for (i, (a, b)) in steps.iter().enumerate() {
                    @let ha = *a as f64 / max * 24.0;
                    @let hb = *b as f64 / max * 24.0;
                    @if *a > 0 { rect.ink x=(f(i as f64 * w + w * 0.1)) y=(f(24.0 - ha)) width=(f(w * 0.8)) height=(f(ha)) {} }
                    @if *b > 0 { rect class=(marked) x=(f(i as f64 * w + w * 0.1)) y=(f(24.0 - ha - hb)) width=(f(w * 0.8)) height=(f(hb)) {} }
                }
            }
            span.small.muted { (note) }
        }
    }
}

/// A small trend of one value per step, such as a median; a step without one (`None`)
/// draws nothing, which is not a zero.
pub(crate) fn medians(title: &str, value: &str, note: &str, steps: &[Option<i64>]) -> Html {
    let max = steps.iter().flatten().copied().max().unwrap_or(0).max(1) as f64;
    let n = steps.len().max(1) as f64;
    let w = 100.0 / n;
    html! {
        div.trend {
            div.trend-head { span.small.muted { (title) } strong { (value) } }
            svg.spark viewBox="0 0 100 24" preserveAspectRatio="none" role="img" aria-label={ (title) ": " (value) ", " (note) } {
                @for (i, v) in steps.iter().enumerate() {
                    @if let Some(v) = v {
                        @let h = (*v as f64 / max * 24.0).max(0.5);
                        rect.ink x=(f(i as f64 * w + w * 0.1)) y=(f(24.0 - h)) width=(f(w * 0.8)) height=(f(h)) {}
                    }
                }
            }
            span.small.muted { (note) }
        }
    }
}

/// One lane of the timeline: an account and the requests that finished on it.
pub(crate) struct Lane {
    /// The account's auth index: lanes and marks are matched by it.
    pub key: String,
    /// The account or API-key group name; it may be cut short.
    pub name: String,
    /// A masked API key shown whole after the name.
    pub hint: String,
    pub sub: String,
    pub lamp: &'static str,
    /// `(start, end, failed, href, title)` per request.
    pub marks: Vec<(i64, i64, bool, String, String)>,
}

/// Requests per account over `[from, to]`, each a link to its detail.
pub(crate) fn timeline(lanes: &[Lane], from: i64, to: i64) -> Html {
    let span = (to - from).max(1) as f64;
    let x = |t: i64| ((t - from).max(0) as f64 / span * 100.0).min(100.0);
    html! {
        div.timeline role="group" aria-label="Requests per account" {
            @for lane in lanes {
                div.lane {
                    div.lane-name {
                        span class={ "dot " (lane.lamp) } {}
                        span.lane-label {
                            span.ellipsis { (lane.name) }
                            @if !lane.hint.is_empty() { span.nowrap { "\u{a0}· " (lane.hint) } }
                        }
                        @if !lane.sub.is_empty() { span.small.muted.nowrap { (lane.sub) } }
                    }
                    svg.lane-track viewBox="0 0 100 10" preserveAspectRatio="none" role="img" aria-label={ (lane.name) @if !lane.hint.is_empty() { " · " (lane.hint) } ": " (super::fmt::plural_s(lane.marks.len() as i64, "request")) } {
                        line.axis x1="0" y1="5" x2="100" y2="5" {}
                        @for (start, end, failed, href, title) in &lane.marks {
                            @let x0 = x(*start);
                            @let w = (x(*end) - x0).max(0.6);
                            a href=(href) {
                                title { (title) }
                                rect class=(if *failed { "bad" } else { "ok" }) x=(f(x0)) y="2" width=(f(w)) height="6" rx="1" {}
                            }
                        }
                    }
                }
            }
        }
    }
}
