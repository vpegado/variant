//! Server-rendered SVG line chart: cumulative conversion rate per variant.
//!
//! Colors are categorical slots (`--series-N` in app.css), assigned by the
//! variant's fixed position so a variant keeps its color everywhere.

use maud::{Markup, html};

pub struct Series {
    pub label: String,
    /// Categorical slot, 1-based, from the variant's position.
    pub slot: usize,
    /// One value per day (None = no exposed units yet).
    pub values: Vec<Option<f64>>,
    pub exposed: Vec<i64>,
}

const W: f64 = 960.0;
const H: f64 = 280.0;
const PAD_L: f64 = 48.0;
const PAD_T: f64 = 12.0;
const PAD_B: f64 = 28.0;

/// A "nice" axis maximum and step for rates in [0, 1].
fn nice_scale(max: f64) -> (f64, f64) {
    let max = if max <= 0.0 { 0.01 } else { max * 1.1 };
    let raw_step = max / 4.0;
    let magnitude = 10f64.powf(raw_step.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * magnitude)
        .find(|s| *s >= raw_step)
        .unwrap_or(raw_step);
    ((max / step).ceil() * step, step)
}

fn pct(v: f64) -> String {
    let p = v * 100.0;
    if p >= 10.0 || p == 0.0 {
        format!("{p:.0} %")
    } else {
        format!("{p:.1} %")
    }
}

pub fn conversion_chart(days: &[String], series: &[Series]) -> Markup {
    rate_chart("Cumulative conversion rate", "units", days, series)
}

/// A line chart of rates per day; `of` names what `exposed` counts.
pub fn rate_chart(title: &str, of: &str, days: &[String], series: &[Series]) -> Markup {
    let max = series
        .iter()
        .flat_map(|s| s.values.iter().flatten())
        .fold(0.0f64, |a, b| a.max(*b));
    let (y_max, step) = nice_scale(max);
    // Rates never pass 100 %: don't draw room above it.
    let y_max = if max <= 1.0 && y_max > 1.0 {
        1.0
    } else {
        y_max
    };
    let plot_h = H - PAD_T - PAD_B;
    let n = days.len();
    let y = |v: f64| PAD_T + plot_h * (1.0 - v / y_max);
    let ticks: Vec<f64> = (0..)
        .map(|i| i as f64 * step)
        .take_while(|t| *t <= y_max + 1e-12)
        .collect();
    // At most ~6 x labels, always including the last day.
    let every = n.div_ceil(6).max(1);
    let x_labels: Vec<usize> = (0..n)
        .filter(|i| (n - 1 - i).is_multiple_of(every))
        .collect();

    // End labels for <= 4 series, unless two would collide (then the legend carries identity).
    let mut ends: Vec<(f64, usize)> = series
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.values.iter().rev().flatten().next().map(|v| (y(*v), i)))
        .collect();
    ends.sort_by(|a, b| a.0.total_cmp(&b.0));
    let direct_labels = series.len() <= 4 && ends.windows(2).all(|w| w[1].0 - w[0].0 >= 14.0);
    let pad_r = if direct_labels { 120.0 } else { 16.0 };
    let plot_w = W - PAD_L - pad_r;
    let x = |i: usize| {
        if n <= 1 {
            PAD_L + plot_w / 2.0
        } else {
            PAD_L + plot_w * i as f64 / (n - 1) as f64
        }
    };

    let summary = series
        .iter()
        .map(|s| {
            format!(
                "{}: {}",
                s.label,
                s.values
                    .iter()
                    .rev()
                    .flatten()
                    .next()
                    .map(|v| pct(*v))
                    .unwrap_or("–".into())
            )
        })
        .collect::<Vec<_>>()
        .join(", ");

    html! {
        figure.chart {
            figcaption {
                span.chart-title { (title) }
                @if series.len() >= 2 {
                    ul.legend {
                        @for s in series {
                            li { span class={ "key s" (s.slot) } {} (s.label) }
                        }
                    }
                }
            }
            svg viewBox={ "0 0 " (W) " " (H) } role="img" aria-label={ (title) " by day. Latest: " (summary) } {
                g.grid {
                    @for t in &ticks {
                        line x1=(PAD_L) x2=(W - pad_r) y1=(y(*t)) y2=(y(*t)) {}
                        text.axis x=(PAD_L - 8.0) y=(y(*t) + 4.0) text-anchor="end" { (pct(*t)) }
                    }
                }
                @for i in &x_labels {
                    text.axis x=(x(*i)) y=(H - 8.0) text-anchor="middle" { (days[*i].get(5..).unwrap_or(&days[*i])) }
                }
                @for s in series {
                    @let points: Vec<(f64, f64)> = s.values.iter().enumerate().filter_map(|(i, v)| v.map(|v| (x(i), y(v)))).collect();
                    g class={ "series s" (s.slot) } {
                        @if points.len() > 1 {
                            path.line d=(points.iter().enumerate().map(|(i, (px, py))| format!("{}{px:.1},{py:.1}", if i == 0 { "M" } else { "L" })).collect::<String>()) {}
                        }
                        @if let Some((px, py)) = points.last() {
                            circle.end cx=(format!("{px:.1}")) cy=(format!("{py:.1}")) r="4" {}
                            @if direct_labels {
                                text.end-label x=(px + 10.0) y=(py + 4.0) {
                                    (s.label) " " (s.values.iter().rev().flatten().next().map(|v| pct(*v)).unwrap_or_default())
                                }
                            }
                        }
                        // Generous invisible hit targets with native tooltips.
                        @for (i, v) in s.values.iter().enumerate() {
                            @if let Some(v) = v {
                                circle.hit cx=(format!("{:.1}", x(i))) cy=(format!("{:.1}", y(*v))) r="10" {
                                    title { (s.label) " · " (days[i]) ": " (format!("{:.2} %", v * 100.0)) " of " (s.exposed[i]) " " (of) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Bars of a count per day; hidden (small) days show as gaps.
pub fn count_chart(title: &str, days: &[String], values: &[Option<i64>]) -> Markup {
    let max = values.iter().flatten().copied().max().unwrap_or(0).max(1) as f64;
    let (y_max, step) = {
        let raw = max * 1.1 / 4.0;
        let magnitude = 10f64.powf(raw.log10().floor()).max(1.0);
        let step = [1.0, 2.0, 2.5, 5.0, 10.0]
            .iter()
            .map(|m| (m * magnitude).round().max(1.0))
            .find(|s| *s >= raw)
            .unwrap_or(raw.ceil());
        (((max * 1.1) / step).ceil() * step, step)
    };
    let pad_r = 16.0;
    let plot_w = W - PAD_L - pad_r;
    let plot_h = H - PAD_T - PAD_B;
    let n = values.len().max(1);
    let slot = plot_w / n as f64;
    let bar = (slot * 0.7).max(1.0);
    let y = |v: f64| PAD_T + plot_h * (1.0 - v / y_max);
    let ticks: Vec<f64> = (0..)
        .map(|i| i as f64 * step)
        .take_while(|t| *t <= y_max + 1e-9)
        .collect();
    let every = n.div_ceil(6).max(1);
    html! {
        figure.chart {
            figcaption { span.chart-title { (title) } }
            svg viewBox={ "0 0 " (W) " " (H) } role="img" aria-label={ (title) " per day" } {
                g.grid {
                    @for t in &ticks {
                        line x1=(PAD_L) x2=(W - pad_r) y1=(y(*t)) y2=(y(*t)) {}
                        text.axis x=(PAD_L - 8.0) y=(y(*t) + 4.0) text-anchor="end" { (super::ui::fmt_int(*t as i64)) }
                    }
                }
                @for (i, day) in days.iter().enumerate() {
                    @let cx = PAD_L + slot * (i as f64 + 0.5);
                    @if (n - 1 - i).is_multiple_of(every) {
                        text.axis x=(format!("{cx:.1}")) y=(H - 8.0) text-anchor="middle" { (day.get(5..).unwrap_or(day)) }
                    }
                    @if let Some(Some(v)) = values.get(i) {
                        rect.bar x=(format!("{:.1}", cx - bar / 2.0)) y=(format!("{:.1}", y(*v as f64))) width=(format!("{bar:.1}")) height=(format!("{:.1}", PAD_T + plot_h - y(*v as f64))) {
                            title { (day) ": " (super::ui::fmt_int(*v)) }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nice_scales() {
        assert_eq!(nice_scale(0.0), (0.01, 0.0025));
        let (max, step) = nice_scale(0.123);
        assert!(max >= 0.123 * 1.1 && (max / step - (max / step).round()).abs() < 1e-9);
    }

    #[test]
    fn renders_series() {
        let html = conversion_chart(
            &["2026-12-01".into(), "2026-12-02".into()],
            &[
                Series {
                    label: "control".into(),
                    slot: 1,
                    values: vec![Some(0.1), Some(0.12)],
                    exposed: vec![10, 20],
                },
                Series {
                    label: "treatment".into(),
                    slot: 2,
                    values: vec![None, Some(0.2)],
                    exposed: vec![0, 5],
                },
            ],
        )
        .into_string();
        assert!(html.contains("treatment 20 %"));
        assert!(html.contains("class=\"series s2\""));
    }
}
