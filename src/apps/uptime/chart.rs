//! The response-time chart, drawn as SVG. Tooltips are plain CSS (see app.css).

use super::Point;
use crate::config::Config;
use crate::clock::{clock, time};
use crate::date::{Date, MONTHS};
use maud::{html, Markup};

const WIDTH: f64 = 900.0;
const HEIGHT: f64 = 230.0;
const LEFT: f64 = 60.0;
const RIGHT: f64 = 888.0;
const TOP: f64 = 12.0;
const BOTTOM: f64 = 196.0;
const TIP_WIDTH: f64 = 172.0;

fn round_up(value: u64) -> u64 {
    let unit = 10u64.pow(value.max(10).ilog10());
    [1, 2, 4, 5, 10].iter().map(|n| n * unit).find(|n| *n >= value).unwrap_or(value)
}

/// Splits points into unbroken lines. A line ends at an outage, or where
/// checks are missing for clearly longer than their usual interval.
fn lines(points: &[Point], step_ms: u64, interval_ms: u64) -> Vec<Vec<(usize, u64)>> {
    let longest = step_ms.max(interval_ms) * 5 / 2;
    let mut lines: Vec<Vec<(usize, u64)>> = vec![vec![]];
    let mut previous = None;
    for (i, point) in points.iter().enumerate() {
        match point.avg_ms {
            Some(ms) => {
                if previous.is_some_and(|at| point.at - at > longest) {
                    lines.push(vec![]);
                }
                lines.last_mut().unwrap().push((i, ms));
                previous = Some(point.at);
            }
            None if point.down > 0 => lines.push(vec![]),
            None => {}
        }
    }
    lines.retain(|line| !line.is_empty());
    lines
}

pub fn draw(config: &Config, points: &[Point], step_ms: u64, interval_ms: u64) -> Markup {
    let max = round_up(points.iter().filter_map(|p| p.avg_ms).max().unwrap_or(0));
    let last = points.len() - 1;
    let x = |i: usize| LEFT + i as f64 / last as f64 * (RIGHT - LEFT);
    let y = |ms: u64| BOTTOM - ms as f64 / max as f64 * (BOTTOM - TOP);
    let show_day = step_ms * 96 > 2 * 86_400_000;
    let checked: Vec<usize> = (0..points.len()).filter(|i| points[*i].up + points[*i].down > 0).collect();
    // Each point answers to the pointer up to halfway to its neighbours.
    let halfway = |n: usize| (x(checked[n - 1]) + x(checked[n])) / 2.0;
    html! {
        div class="chart" {
            svg viewBox={ "0 0 " (WIDTH) " " (HEIGHT) } role="img" aria-label="Response time. The same values are in the table below." {
                @for ms in [0, max / 2, max] {
                    line class="grid" x1=(LEFT) x2=(RIGHT) y1=(y(ms)) y2=(y(ms)) {}
                    text x=(LEFT - 8.0) y=(y(ms) + 4.0) text-anchor="end" { (ms) " ms" }
                }
                @for (i, anchor) in [(0, "start"), (last / 2, "middle"), (last, "end")] {
                    text x=(x(i)) y=(HEIGHT - 6.0) text-anchor=(anchor) { (short_time(config, points[i].at, show_day)) }
                }
                @for line in lines(points, step_ms, interval_ms) {
                    @if let [(i, ms)] = line[..] {
                        circle class="dot" cx=(x(i)) cy=(y(ms)) r="4" {}
                    } @else {
                        polyline class="line" points=(line.iter().map(|(i, ms)| format!("{:.1},{:.1}", x(*i), y(*ms))).collect::<Vec<_>>().join(" ")) {}
                    }
                }
                @for (i, point) in points.iter().enumerate().filter(|(_, p)| p.down > 0) {
                    rect class="outage" x=(x(i) - 3.0) y=(BOTTOM + 3.0) width="6" height="6" rx="1" { title { (point.down) " failed" } }
                }
                @for (n, &i) in checked.iter().enumerate() {
                    @let point = &points[i];
                    @let from = if n == 0 { LEFT } else { halfway(n) };
                    @let to = if n + 1 == checked.len() { WIDTH } else { halfway(n + 1) };
                    @let tip_x = (x(i) + 10.0).min(RIGHT - TIP_WIDTH);
                    g class="point" {
                        rect class="hit" x=(from) y="0" width=(to - from) height=(HEIGHT) {}
                        g class="detail" {
                            line class="hair" x1=(x(i)) x2=(x(i)) y1=(TOP) y2=(BOTTOM) {}
                            @if let Some(ms) = point.avg_ms { circle class="dot" cx=(x(i)) cy=(y(ms)) r="5" {} }
                            rect class="tip" x=(tip_x) y=(TOP) width=(TIP_WIDTH) height="64" rx="7" {}
                            text class="value" x=(tip_x + 10.0) y=(TOP + 20.0) { (value(point)) }
                            text x=(tip_x + 10.0) y=(TOP + 38.0) { (time(config, point.at)) }
                            text x=(tip_x + 10.0) y=(TOP + 55.0) { (point.down) " of " (point.up + point.down) " checks failed" }
                        }
                    }
                }
            }
        }
        p class="muted small" { "Average of successful checks. Red squares mark failed checks." }
        details {
            summary { "Show as a table" }
            table {
                thead { tr { th { "From" } th class="num" { "Response" } th class="num" { "Failed" } } }
                tbody { @for point in points.iter().rev().filter(|p| p.up + p.down > 0) {
                    tr { td { (time(config, point.at)) } td class="num" { (value(point)) } td class="num" { (point.down) } }
                } }
            }
        }
    }
}

fn value(point: &Point) -> String {
    point.avg_ms.map_or_else(|| "Down".into(), |ms| format!("{ms} ms"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_breaks_at_outages_and_long_gaps_only() {
        let point = |at, avg_ms, down| Point { at, avg_ms, up: u64::from(avg_ms.is_some()), down };
        let points = [point(0, Some(5), 0), point(10, None, 0), point(20, Some(6), 0), point(30, None, 1),
            point(40, Some(7), 0), point(100, Some(8), 0)];
        let sizes: Vec<_> = lines(&points, 10, 20).iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 1, 1]);
    }

    #[test]
    fn the_scale_rounds_up_to_friendly_numbers() {
        assert_eq!([0, 10, 11, 163, 401, 999].map(round_up), [10, 10, 20, 200, 500, 1000]);
    }
}

/// A short chart label: the day for long ranges, the clock for short ones.
fn short_time(config: &Config, ms: u64, show_day: bool) -> String {
    let (_, month, day) = Date::at(config, ms).parts();
    if show_day { format!("{day} {}", MONTHS[month - 1]) } else { clock(config, ms) }
}
