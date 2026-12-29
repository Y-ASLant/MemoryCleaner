use super::*;
use crate::auto_cleanup::AutoCleanupStatus;
use crate::ui::layout::{CONTROL_HEIGHT, SELECTOR_WIDTH};

fn language_options() -> [(&'static str, String); 4] {
    [
        ("auto", t!("settings.language_auto").to_string()),
        ("zh-TW", t!("settings.language_tw").to_string()),
        ("zh-CN", t!("settings.language_zh").to_string()),
        ("en", t!("settings.language_en").to_string()),
    ]
}

struct SwitchRowConfig {
    id: &'static str,
    icon: IconName,
    title: String,
    description: String,
    checked: bool,
    disabled: bool,
}

fn switch_row_app(
    config: SwitchRowConfig,
    muted: Hsla,
    foreground: Hsla,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    settings_row(
        config.icon,
        config.title,
        config.description,
        Switch::new(config.id)
            .checked(config.checked)
            .disabled(config.disabled)
            .on_click(on_click),
        SettingsRowStyle {
            muted,
            description_color: muted,
            foreground,
            dim: false,
        },
    )
}

fn render_version_row(cx: &App) -> impl IntoElement {
    let muted_fg = cx.theme().muted_foreground;

    h_flex()
        .w_full()
        .justify_center()
        .items_center()
        .gap_2()
        .child(div().text_sm().text_color(muted_fg).child(format!(
            "{} v{}",
            crate::version::APP_NAME,
            crate::version::VERSION
        )))
        .child(div().text_sm().text_color(muted_fg).child("·"))
        .child(
            Link::new("version-link")
                .href(crate::version::REPO_URL)
                .child("GitHub"),
        )
}

fn render_language_selector(
    weak: &WeakEntity<MemoryCleanerApp>,
    muted: Hsla,
    foreground: Hsla,
    cx: &App,
) -> impl IntoElement {
    let current = {
        let app = weak.upgrade();
        app.as_ref()
            .map(|a| a.read(cx).settings.language.clone())
            .unwrap_or_else(|| "auto".into())
    };

    let options = language_options();
    let current_label = options
        .iter()
        .find(|(k, _)| *k == current.as_str())
        .map(|(_, l)| l.clone())
        .unwrap_or_else(|| t!("settings.language_auto").to_string());

    settings_row(
        IconName::Globe,
        t!("settings.language").to_string(),
        t!("settings.language_desc").to_string(),
        {
            let weak = weak.clone();
            Button::new("language-select")
                .ghost()
                .small()
                .min_w(px(SELECTOR_WIDTH))
                .label(current_label)
                .dropdown_caret(true)
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    let weak = weak.clone();
                    let current = current.clone();
                    options.iter().fold(menu, |menu, (value, label)| {
                        let value = (*value).to_string();
                        let label = label.clone();
                        let checked = current == value;
                        let weak = weak.clone();
                        menu.item(PopupMenuItem::new(label).checked(checked).on_click(
                            move |_, _, cx| {
                                let _ = weak.update(cx, |app, cx| {
                                    if app.settings.language != value {
                                        app.settings.language = value.clone();
                                        app.apply_locale(cx);
                                    }
                                });
                            },
                        ))
                    })
                })
        },
        SettingsRowStyle {
            muted,
            description_color: muted,
            foreground,
            dim: false,
        },
    )
}

fn cleanup_hotkey_display(
    recording: bool,
    chord: &str,
    border: Hsla,
    background: Hsla,
    foreground: Hsla,
    primary: Hsla,
    muted: Hsla,
) -> Div {
    if recording {
        div().child(
            Label::new(t!("settings.cleanup_hotkey_recording").to_string())
                .text_sm()
                .text_color(primary),
        )
    } else if let Some(keystroke) = HotkeyBinding::chord_to_keystroke(chord) {
        div().child(
            Kbd::new(keystroke)
                .bg(background)
                .border_color(border)
                .text_color(foreground),
        )
    } else {
        div().child(Label::new(chord.to_string()).text_sm().text_color(muted))
    }
}

const AUTO_CLEANUP_THRESHOLD_OPTIONS: &[u32] = &[0, 70, 75, 80, 85, 90, 95];

fn format_threshold_value(value: u32) -> String {
    if value == 0 {
        t!("settings.auto_cleanup_option_off").to_string()
    } else {
        format!("{value}%")
    }
}

fn auto_cleanup_description(status: AutoCleanupStatus, threshold: u32) -> String {
    match status {
        AutoCleanupStatus::Disabled => t!("settings.auto_cleanup_status_disabled"),
        AutoCleanupStatus::NoAreas => t!("settings.auto_cleanup_status_no_areas"),
        AutoCleanupStatus::MonitorFailed => t!("settings.auto_cleanup_status_failed"),
        AutoCleanupStatus::ThresholdOnly => t!(
            "settings.auto_cleanup_status_threshold_only",
            threshold = format_threshold_value(threshold)
        ),
        AutoCleanupStatus::Monitoring if threshold == 0 => {
            t!("settings.auto_cleanup_status_low_memory")
        }
        AutoCleanupStatus::Monitoring => t!(
            "settings.auto_cleanup_status_threshold",
            threshold = format_threshold_value(threshold)
        ),
    }
    .into_owned()
}

fn render_auto_cleanup_row(
    weak: &WeakEntity<MemoryCleanerApp>,
    status: AutoCleanupStatus,
    threshold: u32,
    cx: &App,
) -> impl IntoElement {
    let toggle = weak.clone();
    let controls = h_flex()
        .items_center()
        .gap_2()
        .when(status.can_retry(), |row| {
            let retry = weak.clone();
            row.child(
                Button::new("retry-low-memory-monitor")
                    .small()
                    .label(t!("settings.retry").to_string())
                    .on_click(move |_, _, cx| {
                        let _ = retry.update(cx, |app, cx| app.retry_low_memory_monitor(cx));
                    }),
            )
        })
        .child(
            Switch::new("dialog-switch-auto-cleanup")
                .checked(status != AutoCleanupStatus::Disabled)
                .on_click(move |checked, _, cx| {
                    let _ = toggle.update(cx, |app, cx| app.set_auto_cleanup_enabled(*checked, cx));
                }),
        );
    let muted = cx.theme().muted_foreground;
    settings_row(
        IconName::Play,
        t!("settings.auto_cleanup").to_string(),
        auto_cleanup_description(status, threshold),
        controls,
        SettingsRowStyle {
            muted,
            description_color: if status.can_retry() {
                cx.theme().danger
            } else {
                muted
            },
            foreground: cx.theme().foreground,
            dim: false,
        },
    )
}

fn render_auto_cleanup_threshold_row(
    weak: &WeakEntity<MemoryCleanerApp>,
    current: u32,
    dim: bool,
    cooldown: std::time::Duration,
    muted: Hsla,
    foreground: Hsla,
) -> impl IntoElement {
    let weak_row = weak.clone();

    settings_row(
        IconName::ChartPie,
        t!("settings.auto_cleanup_threshold").to_string(),
        if !dim && current > 0 && cooldown > crate::auto_cleanup::AUTO_CLEANUP_THRESHOLD_COOLDOWN {
            t!(
                "settings.auto_cleanup_backoff",
                minutes = cooldown.as_secs() / 60
            )
            .to_string()
        } else {
            t!("settings.auto_cleanup_threshold_desc").to_string()
        },
        Button::new("dialog-select-auto-cleanup-threshold")
            .ghost()
            .small()
            .min_w(px(SELECTOR_WIDTH))
            .label(format_threshold_value(current))
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                AUTO_CLEANUP_THRESHOLD_OPTIONS
                    .iter()
                    .fold(menu, |menu, value| {
                        let value = *value;
                        let checked = current == value;
                        let weak = weak_row.clone();
                        menu.item(
                            PopupMenuItem::new(format_threshold_value(value))
                                .checked(checked)
                                .on_click(move |_, _, cx| {
                                    let _ = weak.update(cx, |app, cx| {
                                        app.set_auto_cleanup_threshold(value, cx);
                                    });
                                }),
                        )
                    })
            }),
        SettingsRowStyle {
            muted,
            description_color: muted,
            foreground,
            dim,
        },
    )
}

fn render_cleanup_hotkey_row(
    weak: &WeakEntity<MemoryCleanerApp>,
    muted: Hsla,
    foreground: Hsla,
    cx: &App,
) -> impl IntoElement {
    let Some(app) = weak.upgrade() else {
        return div().into_any_element();
    };

    let app = app.read(cx);
    let enabled = app.settings.cleanup_hotkey_enabled;
    let recording = app.cleanup_hotkey_recording;
    let chord = app.settings.cleanup_hotkey.clone();
    let focus = app.hotkey_capture_focus.clone();
    let border = cx.theme().border;
    let background = cx.theme().background;
    let primary = cx.theme().primary;
    let radius = cx.theme().radius;

    let weak_switch = weak.clone();
    let weak_capture = weak.clone();
    let focus_capture = focus.clone();

    settings_row(
        IconName::ALargeSmall,
        t!("settings.cleanup_hotkey").to_string(),
        if app.cleanup_hotkey_failed {
            t!("settings.cleanup_hotkey_failed").to_string()
        } else {
            t!("settings.cleanup_hotkey_desc").to_string()
        },
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .child(
                div()
                    .id("cleanup-hotkey-capture")
                    .track_focus(&focus)
                    .min_w(px(SELECTOR_WIDTH))
                    .h(px(CONTROL_HEIGHT - 4.))
                    .px_2()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius)
                    .border_1()
                    .border_color(if recording { primary } else { border })
                    .bg(background)
                    .when(enabled, |this| this.cursor_pointer())
                    .when(!enabled, |this| this.opacity(0.5))
                    .on_key_down({
                        let weak = weak_capture.clone();
                        move |event, _, cx| {
                            let _ = weak.update(cx, |app, cx| {
                                app.handle_cleanup_hotkey_key(event, cx);
                            });
                        }
                    })
                    .on_click({
                        let weak = weak_capture;
                        move |_, window, cx| {
                            if !enabled {
                                return;
                            }
                            let _ = weak.update(cx, |app, cx| {
                                app.start_cleanup_hotkey_recording(window, cx);
                            });
                            window.focus(&focus_capture, cx);
                        }
                    })
                    .child(cleanup_hotkey_display(
                        recording, &chord, border, background, foreground, primary, muted,
                    )),
            )
            .child(
                Switch::new("dialog-switch-cleanup-hotkey")
                    .checked(enabled)
                    .on_click({
                        let weak = weak_switch;
                        move |checked, _, cx| {
                            let _ = weak.update(cx, |app, cx| {
                                app.set_cleanup_hotkey_enabled(*checked, cx);
                            });
                        }
                    }),
            ),
        SettingsRowStyle {
            muted,
            description_color: if app.cleanup_hotkey_failed {
                cx.theme().danger
            } else {
                muted
            },
            foreground,
            dim: false,
        },
    )
    .into_any_element()
}

pub fn render_window_behavior_dialog(
    weak: WeakEntity<MemoryCleanerApp>,
    notifications_blocked: bool,
    cx: &App,
) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    let foreground = cx.theme().foreground;

    let Some(app) = weak.upgrade() else {
        return v_flex()
            .w_full()
            .child(div().w_full().pt(px(4.)).child(render_version_row(cx)));
    };

    let state = app.read(cx);
    let settings = &state.settings;
    let startup_pending = state.startup_setting_pending;
    let startup_failed = state.startup_setting_failed;
    let load_failed = settings.load_error.is_some();
    let save_failed = state.settings_save_failed;
    let auto_cleanup = state.auto_cleanup_status();

    v_flex()
        .w_full()
        .gap(px(2.))
        .when(load_failed || save_failed, |view| {
            view.child(
                Label::new(if let Some(location) = &settings.load_error {
                    format!("{}\n{location}", t!("settings.load_failed"))
                } else {
                    t!("settings.save_failed").to_string()
                })
                .text_sm()
                .text_color(cx.theme().danger),
            )
        })
        .child(render_language_selector(&weak, muted, foreground, cx))
        .child(render_cleanup_hotkey_row(&weak, muted, foreground, cx))
        .child(render_auto_cleanup_row(
            &weak,
            auto_cleanup,
            settings.auto_cleanup_threshold,
            cx,
        ))
        .child(render_auto_cleanup_threshold_row(
            &weak,
            settings.auto_cleanup_threshold,
            matches!(
                auto_cleanup,
                AutoCleanupStatus::Disabled | AutoCleanupStatus::NoAreas
            ),
            state.threshold_schedule.cooldown(),
            muted,
            foreground,
        ))
        .child(switch_row_app(
            SwitchRowConfig {
                id: "dialog-switch-always-on-top",
                icon: IconName::Star,
                title: t!("settings.always_on_top").to_string(),
                description: t!("settings.always_on_top_desc").to_string(),
                checked: settings.always_on_top,
                disabled: false,
            },
            muted,
            foreground,
            {
                let weak = weak.clone();
                move |checked, window, cx| {
                    let _ = weak.update(cx, |app, cx| {
                        app.set_always_on_top(*checked, window, cx);
                    });
                }
            },
        ))
        .child(switch_row_app(
            SwitchRowConfig {
                id: "dialog-switch-close-to-tray",
                icon: IconName::Minimize,
                title: t!("settings.close_to_tray").to_string(),
                description: t!("settings.close_to_tray_desc").to_string(),
                checked: settings.close_to_notification_area,
                disabled: false,
            },
            muted,
            foreground,
            {
                let weak = weak.clone();
                move |checked, _window, cx| {
                    let _ = weak.update(cx, |app, cx| {
                        app.set_close_to_tray(*checked, cx);
                    });
                }
            },
        ))
        .child(switch_row_app(
            SwitchRowConfig {
                id: "dialog-switch-run-at-startup",
                icon: IconName::Play,
                title: t!("settings.run_at_startup").to_string(),
                description: if startup_pending {
                    t!("settings.run_at_startup_pending").to_string()
                } else if startup_failed {
                    t!("settings.run_at_startup_failed").to_string()
                } else {
                    t!("settings.run_at_startup_desc").to_string()
                },
                checked: settings.run_at_startup,
                disabled: startup_pending || load_failed,
            },
            if startup_failed {
                cx.theme().danger
            } else {
                muted
            },
            foreground,
            {
                let weak = weak.clone();
                move |checked, _window, cx| {
                    let _ = weak.update(cx, |app, cx| {
                        app.set_run_at_startup(*checked, cx);
                    });
                }
            },
        ))
        .child(switch_row_app(
            SwitchRowConfig {
                id: "dialog-switch-optimization-notifications",
                icon: IconName::Bell,
                title: t!("settings.optimization_notifications").to_string(),
                description: if notifications_blocked {
                    t!("notification.blocked").to_string()
                } else {
                    t!("settings.optimization_notifications_desc").to_string()
                },
                checked: settings.show_optimization_notifications,
                disabled: false,
            },
            muted,
            foreground,
            {
                let weak = weak.clone();
                move |checked, _window, cx| {
                    let _ = weak.update(cx, |app, cx| {
                        app.set_show_optimization_notifications(*checked, cx);
                    });
                }
            },
        ))
        .child(switch_row_app(
            SwitchRowConfig {
                id: "dialog-switch-debug-logging",
                icon: IconName::Settings2,
                title: t!("settings.debug_logging").to_string(),
                description: t!("settings.debug_logging_desc").to_string(),
                checked: settings.debug_logging,
                disabled: false,
            },
            muted,
            foreground,
            {
                let weak = weak.clone();
                move |checked, _window, cx| {
                    let _ = weak.update(cx, |app, cx| {
                        app.set_debug_logging(*checked, cx);
                    });
                }
            },
        ))
        .child(
            div()
                .w_full()
                .mt(px(SECTION_GAP))
                .pt(px(SECTION_GAP))
                .border_t_1()
                .border_color(muted.opacity(0.25))
                .child(render_version_row(cx)),
        )
}
