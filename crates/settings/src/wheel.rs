//! Short, even easing for mouse wheel scrolling.
//!
//! egui eases a wheel notch in with a long tail: the last few points keep
//! creeping for a quarter of a second, which reads as a smear on text. Take
//! the line-based wheel events here and hand egui point deltas that finish
//! within about 90 ms. egui applies small point deltas at once, as it does
//! for trackpads.

use sweet_ui::eframe::egui::{self, Event, MouseWheelUnit, Vec2};

/// Time constant of the ease-out: 95% of a notch within three of these.
const TAU: f64 = 0.03;
/// egui smooths point deltas of this length or more; stay below it.
const MAX_STEP: f32 = 7.5;

#[derive(Default)]
pub struct WheelEase {
    remaining: Vec2,
    modifiers: egui::Modifiers,
    source: Option<egui::MouseWheelSource>,
    last_time: Option<f64>,
}

impl WheelEase {
    pub fn process(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let line = ctx.options(|o| o.input_options.line_scroll_speed);
        let page = raw.screen_rect.map_or(600.0, |r| r.height());
        raw.events.retain(|event| match event {
            Event::MouseWheel {
                unit: unit @ (MouseWheelUnit::Line | MouseWheelUnit::Page),
                delta,
                modifiers,
                source,
                ..
            } if !modifiers.ctrl && !modifiers.command => {
                let scale = if *unit == MouseWheelUnit::Line {
                    line
                } else {
                    page
                };
                if delta.x.is_finite() && delta.y.is_finite() && scale.is_finite() {
                    // Reversing direction drops what is left of the old notches.
                    if self.remaining.y * delta.y < 0.0 || self.remaining.x * delta.x < 0.0 {
                        self.remaining = Vec2::ZERO;
                    }
                    let added = *delta * scale;
                    if added.x.is_finite() && added.y.is_finite() {
                        self.remaining += added;
                    }
                    self.modifiers = *modifiers;
                    self.source = Some(*source);
                }
                false
            }
            _ => true,
        });

        let now = raw.time.unwrap_or(0.0);
        if !self.remaining.x.is_finite()
            || !self.remaining.y.is_finite()
            || self.remaining == Vec2::ZERO
        {
            self.remaining = Vec2::ZERO;
            self.last_time = None;
            return;
        }
        let dt = match self.last_time {
            // The first frame of a notch moves at once, without waiting.
            None => 1.0 / 60.0,
            Some(last) => (now - last).clamp(0.0, 0.1),
        };
        self.last_time = Some(now);
        let k = (1.0 - (-dt / TAU).exp()) as f32;
        let mut step = self.remaining * k;
        if (self.remaining - step).length() < 0.5 {
            step = self.remaining;
        }
        self.remaining -= step;

        let pieces = (step.length() / MAX_STEP).ceil().clamp(1.0, 64.0);
        let piece = step / pieces;
        for _ in 0..pieces as usize {
            raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Point,
                delta: piece,
                phase: egui::TouchPhase::Move,
                source: self.source.unwrap_or(egui::MouseWheelSource::Wheel),
                modifiers: self.modifiers,
            });
        }
    }

    /// Whether part of a notch is still to be scrolled. Ask for the next
    /// frame from the UI pass: a repaint asked for in the input hook is lost.
    pub fn pending(&self) -> bool {
        self.remaining != Vec2::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ease: &mut WheelEase, ctx: &egui::Context, time: f64, wheel: Option<f32>) -> f32 {
        let mut raw = egui::RawInput {
            time: Some(time),
            ..Default::default()
        };
        if let Some(lines) = wheel {
            raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: Vec2::new(0.0, lines),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Default::default(),
            });
        }
        ease.process(ctx, &mut raw);
        raw.events
            .iter()
            .map(|e| match e {
                Event::MouseWheel {
                    unit: MouseWheelUnit::Point,
                    delta,
                    ..
                } => {
                    assert!(delta.length() < 8.0);
                    delta.y
                }
                other => panic!("unexpected event {other:?}"),
            })
            .sum()
    }

    #[test]
    fn a_notch_finishes_within_about_ninety_milliseconds() {
        let ctx = egui::Context::default();
        ctx.options_mut(|o| o.input_options.line_scroll_speed = 100.0);
        let mut ease = WheelEase::default();
        let mut moved = frame(&mut ease, &ctx, 0.0, Some(-1.0));
        let mut t = 0.0;
        while t < 0.09 {
            t += 1.0 / 60.0;
            moved += frame(&mut ease, &ctx, t, None);
        }
        assert!((-100.0..=-95.0).contains(&moved), "moved {moved}");
        for _ in 0..10 {
            t += 1.0 / 60.0;
            moved += frame(&mut ease, &ctx, t, None);
        }
        assert_eq!(moved, -100.0);
        assert_eq!(frame(&mut ease, &ctx, t + 0.02, None), 0.0);
    }

    #[test]
    fn zoom_wheel_events_are_left_to_egui() {
        let ctx = egui::Context::default();
        let mut ease = WheelEase::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            delta: Vec2::new(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::CTRL,
        });
        ease.process(&ctx, &mut raw);
        assert!(matches!(
            raw.events.as_slice(),
            [Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                ..
            }]
        ));
    }

    #[test]
    fn ignores_non_finite_and_bounds_huge_wheel_deltas() {
        let ctx = egui::Context::default();
        ctx.options_mut(|o| o.input_options.line_scroll_speed = 100.0);
        let mut ease = WheelEase::default();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut raw = egui::RawInput::default();
            raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: Vec2::new(0.0, bad),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Default::default(),
            });
            ease.process(&ctx, &mut raw);
            assert!(!ease.pending());
            assert!(raw.events.is_empty());
        }

        let mut raw = egui::RawInput {
            time: Some(0.0),
            ..Default::default()
        };
        raw.events.push(Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            delta: Vec2::new(0.0, 10_000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        });
        ease.process(&ctx, &mut raw);
        assert!(raw.events.len() <= 64);
    }
}
