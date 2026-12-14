use super::*;
use sparksmith_update::release::parse_version;

fn release(version: &str) -> Release {
    Release {
        tag: format!("v{version}"),
        version: parse_version(version).unwrap_or_else(semver_zero),
        prerelease: true,
        name: String::new(),
        notes: "Notes".into(),
        published_at: None,
        page: sparksmith_update::RELEASES_PAGE.into(),
        assets: Vec::new(),
    }
}

fn semver_zero() -> sparksmith_update::release::Version {
    sparksmith_update::release::Version::new(0, 0, 0)
}

fn installed(program: &str) -> Outcome {
    Outcome {
        version: "9.0.0".into(),
        program: PathBuf::from(program),
        old_library: PathBuf::from("/old/library"),
    }
}

#[test]
fn restart_starts_the_new_program_only_after_an_update_and_a_close() {
    let mut updater = Updater::default();
    // Nothing installed: Restart asks for nothing.
    assert!(!updater.restart());
    assert_eq!(updater.take_launch(), None);
    updater.installed = Some(Ok(installed("/opt/s/bin/sparksmith-desktop")));
    // Installed, but no Restart pressed: an ordinary quit starts nothing.
    assert_eq!(updater.take_launch(), None);
    assert!(updater.restart());
    assert!(updater.restarting());
    // Cancel at the unsaved-work question: no launch at the next quit.
    updater.cancel_restart();
    assert_eq!(updater.take_launch(), None);
    assert!(updater.restart());
    assert_eq!(
        updater.take_launch(),
        Some(PathBuf::from("/opt/s/bin/sparksmith-desktop"))
    );
    assert_eq!(updater.take_launch(), None, "once");
    // A failed update has nothing to restart into.
    updater.installed = Some(Err("it failed".into()));
    assert!(!updater.restart());
}

#[test]
fn the_settings_keep_the_check_s_memo_field_for_field() {
    let mut settings = UpdateSettings {
        automatic: false,
        ..UpdateSettings::default()
    };
    let memo = Memo {
        last_check: 1.0,
        next_check: 2.0,
        rate_limited_until: 3.0,
        skipped: "0.1.0-alpha.3".into(),
        remind_after: 4.0,
    };
    store(&memo, &mut settings);
    assert_eq!(memo_of(&settings), memo);
    assert!(
        !settings.automatic,
        "the switch is the person's, not the memo's"
    );
}

#[test]
fn the_pill_offers_a_newer_release_until_skipped_or_put_off() {
    let mut updater = Updater::default();
    let mut settings = UpdateSettings::default();
    assert!(updater.offered(&settings).is_none());
    updater.release = Some(release("999.0.0"));
    assert!(updater.offered(&settings).is_some());
    settings.skipped = "999.0.0".into();
    assert!(updater.offered(&settings).is_none());
    settings.skipped.clear();
    settings.remind_after = unix_now() + 3600.0;
    assert!(updater.offered(&settings).is_none());
    settings.remind_after = 0.0;
    // Installed already: Restart now is in the window, not the pill.
    updater.installed = Some(Ok(installed("/opt/s/bin/sparksmith-desktop")));
    assert!(updater.offered(&settings).is_none());
    updater.installed = None;
    // Never this version or an older one.
    updater.release = Some(release(sparksmith_update::current_version()));
    assert!(updater.offered(&settings).is_none());
}

#[test]
fn settings_says_when_the_last_check_was_or_why_there_is_none() {
    let mut updater = Updater::default();
    let mut settings = UpdateSettings::default();
    updater.started = true;
    updater.feed = Some(PathBuf::from("/feed"));
    assert_eq!(updater.status_line(&settings), "Not checked yet.");
    settings.last_check = unix_now() - 2.0 * 3600.0;
    assert_eq!(updater.status_line(&settings), "Last checked 2 hours ago.");
    updater.feed = None;
    if !sparksmith_update::release_build() {
        assert_eq!(
            updater.status_line(&settings),
            "This build doesn't check for updates."
        );
    }
    updater.off = true;
    assert_eq!(
        updater.status_line(&settings),
        "Checks are off (SPARKSMITH_UPDATE_CHECK=0)."
    );
}

#[test]
fn spans_read_as_people_say_them() {
    assert_eq!(ago(10.0), "just now");
    assert_eq!(ago(60.0), "1 minute ago");
    assert_eq!(ago(3599.0), "59 minutes ago");
    assert_eq!(ago(86_400.0 * 3.0), "3 days ago");
    assert_eq!(ago(-5.0), "just now");
}

#[test]
fn transfer_and_relative_time_formatters_cover_all_units() {
    assert_eq!(format_bytes_mb(42_600_000), "42.6 MB");
    assert_eq!(format_bytes_mb(640_000), "640 KB");
    assert_eq!(format_bytes_mb(512), "512 B");

    assert_eq!(
        format_transfer_progress(12_400_000, 80_000_000),
        "12.4 / 80.0 MB"
    );
    assert_eq!(
        format_transfer_progress(12_400_000, 0),
        "12.4 MB downloaded"
    );

    assert_eq!(format_speed(14_200_000), "14.2 MB/s");
    assert_eq!(format_speed(640_000), "640 KB/s");
    assert_eq!(format_speed(500), "500 B/s");

    assert_eq!(format_eta(0), "Finishing…");
    assert_eq!(format_eta(18), "~18 s remaining");
    assert_eq!(format_eta(60), "~1 min remaining");
    assert_eq!(format_eta(135), "~2 min 15 s remaining");
    assert_eq!(format_eta(3600), "~1 h remaining");
    assert_eq!(format_eta(3900), "~1 h 5 min remaining");

    let now = 1_700_000_000.0;
    assert_eq!(format_last_checked(0.0, now), "Never");
    assert_eq!(format_last_checked(now - 25.0, now), "Just now");
    assert_eq!(format_last_checked(now - 12.0 * 60.0, now), "12 min ago");
    assert_eq!(format_last_checked(now - 3600.0, now), "1 hour ago");
    assert_eq!(format_last_checked(now - 3.0 * 3600.0, now), "3 hours ago");
    assert_eq!(format_last_checked(now - 2.0 * 86_400.0, now), "2 days ago");

    assert!(is_prerelease_version("0.1.0-beta.2"));
    assert!(!is_prerelease_version("0.1.0"));
}

#[test]
fn install_stage_segments_track_all_four_steps() {
    let dl = install_stage_segments(Step::Downloading);
    assert_eq!(dl[0].state, StepState::Running);
    assert_eq!(dl[1].state, StepState::Pending);
    assert_eq!(dl[2].state, StepState::Pending);
    assert_eq!(dl[3].state, StepState::Pending);

    let verify = install_stage_segments(Step::Verifying);
    assert_eq!(verify[0].state, StepState::Done);
    assert_eq!(verify[1].state, StepState::Running);
    assert_eq!(verify[2].state, StepState::Pending);

    let unpack = install_stage_segments(Step::Unpacking);
    assert_eq!(unpack[0].state, StepState::Done);
    assert_eq!(unpack[1].state, StepState::Done);
    assert_eq!(unpack[2].state, StepState::Running);
    assert_eq!(unpack[3].state, StepState::Pending);

    let inst = install_stage_segments(Step::Installing);
    assert_eq!(inst[0].state, StepState::Done);
    assert_eq!(inst[1].state, StepState::Done);
    assert_eq!(inst[2].state, StepState::Done);
    assert_eq!(inst[3].state, StepState::Running);
}

fn collect_painted_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
    match shape {
        egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
        egui::epaint::Shape::Vec(v) => {
            for s in v {
                collect_painted_text(s, out);
            }
        }
        _ => {}
    }
}

fn render_updater_text(
    ctx: &egui::Context,
    updater: &mut Updater,
    settings: &mut UpdateSettings,
) -> String {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut texts = Vec::new();
    for _ in 0..2 {
        let out = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = updater.window(ui.ctx(), settings);
            },
        );
        texts.clear();
        for clipped in &out.shapes {
            collect_painted_text(&clipped.shape, &mut texts);
        }
    }
    texts.join("\n")
}

#[test]
fn update_window_renders_header_changelog_and_empty_notes_in_both_themes() {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    let current = sparksmith_update::current_version();
    let prev_dark = theme::is_dark();

    for dark in [true, false] {
        theme::set_dark(dark);

        // Rich Markdown release notes + release date + package size + Pre-release chip.
        let mut rel = release("0.2.0-beta.3");
        rel.published_at = Some("2026-12-13".into());
        rel.notes = "## What's new\n- Richer updater changelog UI\n- Faster routing".into();
        if let Some(asset_name) = install::asset_name("0.2.0-beta.3") {
            rel.assets.push(sparksmith_update::release::Asset {
                name: asset_name,
                url: format!(
                    "{}v0.2.0-beta.3/sparksmith.tar.xz",
                    sparksmith_update::DOWNLOAD_PREFIX
                ),
                size: 42_600_000,
            });
        }
        let mut updater = Updater::default();
        updater.set_shape_for_test(Shape::Folder(PathBuf::from("/opt/sparksmith")));
        updater.release_for_test(rel);
        let mut settings = UpdateSettings::default();
        let text = render_updater_text(&ctx, &mut updater, &mut settings);
        assert!(
            text.contains(&format!("{current} → 0.2.0-beta.3")),
            "version transition missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Pre-release"),
            "Pre-release chip missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Released 2026-12-13"),
            "release date missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("View on GitHub"),
            "GitHub link missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Richer updater changelog UI"),
            "Markdown changelog missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Update now"),
            "Update now CTA missing for in-place shape (dark={dark}): {text}"
        );
        if install::asset_name("0.2.0-beta.3").is_some() {
            assert!(
                text.contains("42.6 MB"),
                "package size missing (dark={dark}): {text}"
            );
        }

        // Empty release notes fallback + Stable chip + download-only shape note.
        let mut empty_rel = release("1.0.0");
        empty_rel.prerelease = false;
        empty_rel.notes = "   \n  ".into();
        let mut updater_empty = Updater::default();
        updater_empty.set_shape_for_test(Shape::Other);
        updater_empty.release_for_test(empty_rel);
        let empty_text = render_updater_text(&ctx, &mut updater_empty, &mut settings);
        assert!(
            empty_text.contains("Stable"),
            "Stable chip missing (dark={dark}): {empty_text}"
        );
        assert!(
            empty_text.contains("No release notes were published for this release."),
            "empty-notes fallback missing (dark={dark}): {empty_text}"
        );
        assert!(
            empty_text.contains("This copy can't replace itself"),
            "non-in-place note missing (dark={dark}): {empty_text}"
        );
    }
    theme::set_dark(prev_dark);
}

#[test]
fn active_install_renders_four_step_rail_speed_and_eta_in_both_themes() {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    let prev_dark = theme::is_dark();

    for dark in [true, false] {
        theme::set_dark(dark);
        let progress = Arc::new(Progress::default());
        progress.set_step(Step::Downloading);
        // 28.4 MB in 2 s => 14.2 MB/s; 51.6 MB left of 80 MB => ceil(51.6/14.2) = 4 s.
        progress.record_transfer(
            28_400_000,
            Some(80_000_000),
            std::time::Duration::from_secs(2),
        );

        let mut updater = Updater::default();
        let _keep_alive =
            updater.install_job_for_test(release("0.2.0-beta.3"), Arc::clone(&progress));
        let mut settings = UpdateSettings::default();
        let text = render_updater_text(&ctx, &mut updater, &mut settings);
        assert!(
            text.contains("Stage 1 of 4 · Download"),
            "4-step rail caption missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("28.4 / 80.0 MB"),
            "MB progress missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("36%"),
            "percentage missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("14.2 MB/s"),
            "speed missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("~4 s remaining"),
            "ETA missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Cancel"),
            "Cancel button missing (dark={dark}): {text}"
        );

        // Transition to Unpacking: Download and Verify done, Unpack active.
        progress.set_step(Step::Unpacking);
        let unpack_text = render_updater_text(&ctx, &mut updater, &mut settings);
        assert!(
            unpack_text.contains("Stage 3 of 4 · Unpack"),
            "Unpack stage missing (dark={dark}): {unpack_text}"
        );
        assert!(
            unpack_text.contains("Download ✓ · Verify ✓"),
            "completed stage trail missing (dark={dark}): {unpack_text}"
        );
    }
    theme::set_dark(prev_dark);
}

#[test]
fn installed_state_renders_ready_to_restart_card_and_actions_in_both_themes() {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    let prev_dark = theme::is_dark();

    for dark in [true, false] {
        theme::set_dark(dark);
        let mut updater = Updater::default();
        updater.installed_for_test(installed("/opt/sparksmith/bin/sparksmith-desktop"));
        let mut settings = UpdateSettings::default();
        let text = render_updater_text(&ctx, &mut updater, &mut settings);
        assert!(
            text.contains("Ready to restart"),
            "Ready to restart chip missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Sparksmith 9.0.0 is installed. Restart to use it."),
            "installed confirmation missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Restart now"),
            "Restart now button missing (dark={dark}): {text}"
        );
        assert!(
            text.contains("Later"),
            "Later button missing (dark={dark}): {text}"
        );
    }
    theme::set_dark(prev_dark);
}

/// P2-8: When the build cannot replace itself (`Shape::Other`), Download is the
/// sole install CTA and uses Primary styling.
#[test]
fn manual_download_shape_styles_download_button_as_primary() {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    let prev_dark = theme::is_dark();
    theme::set_dark(false);
    theme::apply(&ctx);
    let primary_fill = sparksmith_ui::theme::Tokens::get().form_primary_fill;

    let mut updater = Updater::default();
    updater.set_shape_for_test(Shape::Other);
    updater.release_for_test(release("0.2.0-beta.3"));
    let mut settings = UpdateSettings::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut has_primary_rect = false;
    for _ in 0..2 {
        let out = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = updater.window(ui.ctx(), &mut settings);
            },
        );
        fn find_fill(shape: &egui::epaint::Shape, target: egui::Color32) -> bool {
            match shape {
                egui::epaint::Shape::Rect(r) => r.fill == target,
                egui::epaint::Shape::Vec(v) => v.iter().any(|s| find_fill(s, target)),
                _ => false,
            }
        }
        has_primary_rect = out.shapes.iter().any(|c| find_fill(&c.shape, primary_fill));
    }
    theme::set_dark(prev_dark);
    assert!(
        has_primary_rect,
        "Download CTA must render with Primary fill ({primary_fill:?}) when !updates_in_place"
    );
}
