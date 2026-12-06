use super::*;
use sparksmith_update::release::parse_version;

fn release(version: &str) -> Release {
    Release {
        tag: format!("v{version}"),
        version: parse_version(version).unwrap_or_else(semver_zero),
        prerelease: true,
        name: String::new(),
        notes: "Notes".into(),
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
