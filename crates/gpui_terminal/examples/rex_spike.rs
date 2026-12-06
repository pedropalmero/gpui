//! Shows whether a GPUI application can be used comfortably inside a terminal.
//!
//!     cargo run --profile release-fast -p gpui_terminal --example rex_spike
//!
//! With `--bench SECONDS REPORT` it scrolls by itself for a while, types for as long again, writes
//! what it measured to the file REPORT, and quits.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    spike::run();
}

#[cfg(target_os = "macos")]
mod spike {
    use gpui::{
        App, Application, Bounds, ClickEvent, Context, ElementInputHandler, EntityInputHandler,
        FocusHandle, KeyDownEvent, MouseMoveEvent, Pixels, Point, ScrollHandle, SharedString,
        UTF16Selection, UniformListScrollHandle, Window, WindowOptions, canvas, div, point,
        prelude::*, px, rgb, size, uniform_list,
    };
    use gpui_terminal::{FrameStats, TerminalPlatform, frame_stats};
    use std::{
        ops::Range,
        rc::Rc,
        time::{Duration, Instant},
    };

    const LINES: usize = 5000;
    const LINE_HEIGHT: f32 = 20.;

    struct Bench {
        length: Duration,
        report: String,
        started: Instant,
        frames_before_typing: Option<usize>,
    }

    struct Spike {
        focus_handle: FocusHandle,
        scroll_handle: UniformListScrollHandle,
        lines: Rc<Vec<SharedString>>,
        typed: String,
        last_key: SharedString,
        mouse_position: Point<Pixels>,
        clicks: usize,
        selected: Option<usize>,
        auto_scroll: bool,
        bench: Option<Bench>,
    }

    fn summary(stats: &[FrameStats]) -> String {
        let percentiles = |value: fn(&FrameStats) -> Duration| {
            let mut values = stats.iter().map(value).collect::<Vec<_>>();
            values.sort();
            let at = |fraction: f32| {
                values
                    .get(((values.len() as f32 * fraction) as usize).min(values.len() - 1))
                    .map_or(0., |value| value.as_secs_f64() * 1000.)
            };
            format!("median {:.1} ms, p95 {:.1} ms", at(0.5), at(0.95))
        };
        if stats.is_empty() {
            return "no frames".to_string();
        }
        let tiles = stats.iter().map(|stats| stats.tiles_sent).sum::<usize>() as f32;
        format!(
            "{} frames, {:.1} of {} tiles and {:.0} kB per frame, {} unanswered\n  render   {}\n  encode   {}\n  terminal {}",
            stats.len(),
            tiles / stats.len() as f32,
            stats[0].tiles,
            stats.iter().map(|stats| stats.bytes_sent).sum::<usize>() as f32
                / stats.len() as f32
                / 1000.,
            stats.iter().filter(|stats| stats.timed_out).count(),
            percentiles(|stats| stats.render_time),
            percentiles(|stats| stats.encode_time),
            percentiles(|stats| stats.terminal_time),
        )
    }

    impl Spike {
        fn scroll_by(&self, distance: f32) {
            let state = self.scroll_handle.0.borrow();
            let handle: &ScrollHandle = &state.base_handle;
            let limit = LINES as f32 * LINE_HEIGHT * 0.8;
            let mut y = handle.offset().y - px(distance);
            if y < px(-limit) {
                y = px(0.);
            }
            handle.set_offset(point(px(0.), y));
        }

        fn advance_bench(&mut self, cx: &mut Context<Self>) {
            let Some(bench) = &mut self.bench else {
                return;
            };
            let elapsed = bench.started.elapsed();
            if elapsed < bench.length {
                self.scroll_by(30.);
                return;
            }
            let frames_before_typing = *bench
                .frames_before_typing
                .get_or_insert_with(|| frame_stats().len());
            if elapsed < bench.length * 2 {
                self.typed.push('x');
                if self.typed.len() > 60 {
                    self.typed.clear();
                }
                return;
            }
            let stats = frame_stats();
            let (scrolling, typing) = stats.split_at(frames_before_typing.min(stats.len()));
            let seconds = bench.length.as_secs_f32();
            let report = format!(
                "scrolling: {:.1} fps, {}\ntyping: {:.1} fps, {}\n",
                scrolling.len() as f32 / seconds,
                summary(scrolling),
                typing.len() as f32 / seconds,
                summary(typing),
            );
            if let Err(error) = std::fs::write(&bench.report, report) {
                eprintln!("writing {}: {error}", bench.report);
            }
            self.bench = None;
            cx.quit();
        }
    }

    // Takes text the way Zed's editor does.
    impl EntityInputHandler for Spike {
        fn text_for_range(
            &mut self,
            _: Range<usize>,
            _: &mut Option<Range<usize>>,
            _: &mut Window,
            _: &mut Context<Self>,
        ) -> Option<String> {
            None
        }

        fn selected_text_range(
            &mut self,
            _: bool,
            _: &mut Window,
            _: &mut Context<Self>,
        ) -> Option<UTF16Selection> {
            let end = self.typed.encode_utf16().count();
            Some(UTF16Selection {
                range: end..end,
                reversed: false,
            })
        }

        fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
            None
        }

        fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

        fn replace_text_in_range(
            &mut self,
            _: Option<Range<usize>>,
            text: &str,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            self.typed.push_str(text);
            window.invalidate_character_coordinates();
            cx.notify();
        }

        fn replace_and_mark_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: Option<Range<usize>>,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            self.replace_text_in_range(range, text, window, cx);
        }

        fn bounds_for_range(
            &mut self,
            range: Range<usize>,
            bounds: Bounds<Pixels>,
            _: &mut Window,
            _: &mut Context<Self>,
        ) -> Option<Bounds<Pixels>> {
            // Close enough for a proportional font: "Escribe: " and then about 7 px a character.
            let x = px(64. + range.start as f32 * 7.3);
            Some(Bounds::new(
                bounds.origin + point(x, px(4.)),
                size(px(1.), px(20.)),
            ))
        }

        fn character_index_for_point(
            &mut self,
            _: Point<Pixels>,
            _: &mut Window,
            _: &mut Context<Self>,
        ) -> Option<usize> {
            None
        }
    }

    impl Render for Spike {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.advance_bench(cx);
            if self.auto_scroll {
                self.scroll_by(6.);
            }
            if self.auto_scroll || self.bench.is_some() {
                cx.on_next_frame(window, |_, _, cx| cx.notify());
            }

            let stats = frame_stats();
            let recent = &stats[stats.len().saturating_sub(60)..];
            let last = recent.last().copied().unwrap_or_default();
            let total = last.render_time + last.encode_time + last.terminal_time;
            let viewport = window.viewport_size();
            let selected = self.selected;
            let lines = self.lines.clone();

            let button = |id: &'static str, label: String| {
                div()
                    .id(id)
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(0x3b4252))
                    .hover(|style| style.bg(rgb(0x5e81ac)))
                    .active(|style| style.bg(rgb(0x88c0d0)))
                    .cursor_pointer()
                    .child(label)
            };

            div()
                .track_focus(&self.focus_handle)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    let keystroke = &event.keystroke;
                    this.last_key = format!("{keystroke:?}").into();
                    if keystroke.modifiers.control && keystroke.key == "q" {
                        cx.quit();
                    } else if keystroke.key == "backspace" {
                        this.typed.pop();
                    }
                    cx.notify();
                }))
                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                    this.mouse_position = event.position;
                    cx.notify();
                }))
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x2e3440))
                .text_color(rgb(0xeceff4))
                .text_size(px(14.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .p_2()
                        .bg(rgb(0x242933))
                        .child(button("click", format!("Clicks: {}", self.clicks)).on_click(
                            cx.listener(|this, event: &ClickEvent, _, cx| {
                                this.clicks += event.click_count();
                                cx.notify();
                            }),
                        ))
                        .child(
                            button(
                                "scroll",
                                format!(
                                    "Scroll automático: {}",
                                    if self.auto_scroll { "sí" } else { "no" }
                                ),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.auto_scroll = !this.auto_scroll;
                                cx.notify();
                            })),
                        )
                        .child(button("quit", "Salir (Ctrl+Q)".to_string()).on_click(
                            |_, _, cx: &mut App| cx.quit(),
                        ))
                        .child(format!(
                            "{:.0}×{:.0} @{}x · fotograma {:.1} ms · {}/{} trozos · ratón {:.0},{:.0}",
                            f32::from(viewport.width),
                            f32::from(viewport.height),
                            window.scale_factor(),
                            total.as_secs_f32() * 1000.,
                            last.tiles_sent,
                            last.tiles,
                            f32::from(self.mouse_position.x),
                            f32::from(self.mouse_position.y),
                        )),
                )
                .child(
                    div()
                        .relative()
                        .p_2()
                        .bg(rgb(0x3b4252))
                        .child(format!("Escribe: {}▏", self.typed))
                        .child(
                            canvas(|_, _, _| {}, {
                                let focus_handle = self.focus_handle.clone();
                                let entity = cx.entity();
                                move |bounds, _, window, cx| {
                                    window.handle_input(
                                        &focus_handle,
                                        ElementInputHandler::new(bounds, entity),
                                        cx,
                                    );
                                }
                            })
                            .absolute()
                            .size_full(),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(0x81a1c1))
                                .child(self.last_key.clone()),
                        ),
                )
                .child(
                    uniform_list(
                        "lines",
                        self.lines.len(),
                        cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                            range
                                .map(|index| {
                                    div()
                                        .id(index)
                                        .h(px(LINE_HEIGHT))
                                        .flex()
                                        .gap_4()
                                        .px_2()
                                        .font_family("Menlo")
                                        .text_size(px(13.))
                                        .hover(|style| style.bg(rgb(0x3b4252)))
                                        .when(selected == Some(index), |this| this.bg(rgb(0x4c566a)))
                                        .on_click(cx.listener(move |this: &mut Spike, _, _, cx| {
                                            this.selected = Some(index);
                                            cx.notify();
                                        }))
                                        .child(
                                            div()
                                                .w(px(50.))
                                                .text_color(rgb(0x616e88))
                                                .child(format!("{}", index + 1)),
                                        )
                                        .child(lines[index].clone())
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll_handle)
                    .flex_1(),
                )
        }
    }

    pub fn run() {
        let arguments = std::env::args().collect::<Vec<_>>();
        let bench = match arguments.as_slice() {
            [_, flag, seconds, report] if flag == "--bench" => {
                seconds.parse().ok().map(|seconds| Bench {
                    length: Duration::from_secs_f32(seconds),
                    report: report.clone(),
                    started: Instant::now(),
                    frames_before_typing: None,
                })
            }
            _ => None,
        };
        let platform = match TerminalPlatform::new() {
            Ok(platform) => platform,
            Err(error) => {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
        };
        let source = include_str!("../src/platform.rs");
        let lines = source
            .lines()
            .cycle()
            .take(LINES)
            .map(|line| SharedString::from(line.to_string()))
            .collect::<Vec<_>>();

        Application::with_platform(Rc::new(platform)).run(move |cx: &mut App| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                cx.new(|cx| {
                    let focus_handle = cx.focus_handle();
                    focus_handle.focus(window, cx);
                    Spike {
                        focus_handle,
                        scroll_handle: UniformListScrollHandle::new(),
                        lines: Rc::new(lines),
                        typed: String::new(),
                        last_key: "pulsa una tecla".into(),
                        mouse_position: Point::default(),
                        clicks: 0,
                        selected: None,
                        auto_scroll: false,
                        bench,
                    }
                })
            })
            .detach_and_log_err(cx);
        });
    }
}
