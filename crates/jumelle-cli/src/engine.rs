//! The one continuous engine of `jumelle run`, `jumelle watch` and every session the
//! daemon hosts (SPEC §5.4: both ways run the same engine code). It connects (again
//! after failures), keeps the pair locked across reconnections, feeds the status
//! reporter, and runs [`jumelle::run`] under a [`Control`].

use crate::config::Resolved;
use jumelle::{
    Control, Progress, Session, SyncReport, WatchEvent, WatchOptions,
    status::{Reporter, SessionInfo},
};
use std::{io, sync::Arc};

/// A terminal progress display, if any.
pub type Show = Arc<dyn Fn(&Progress<'_>) + Send + Sync>;

/// The reporter that keeps the pair's status.json (ADR 0018), unless nothing is saved
/// for the pair (no state folder) or nothing will change (a dry run).
pub fn reporter(r: &Resolved, command: &str) -> Option<Reporter> {
    (r.state_dir.is_some() && !r.dry_run).then(|| {
        Reporter::new(
            SessionInfo::new(
                command,
                &r.pair.windows_root.display().to_string(),
                &r.pair.linux_root,
                &r.pair.distribution,
            ),
            r.status,
        )
    })
}

/// `base` with the terminal display and the reporter's progress hook.
pub fn options(
    base: &jumelle::SyncOptions,
    show: Option<&Show>,
    reporter: Option<&Reporter>,
) -> jumelle::SyncOptions {
    let show = show.cloned();
    let report = reporter.map(Reporter::progress_hook);
    base.clone().on_progress(move |event| {
        if let Some(show) = &show {
            show(event);
        }
        if let Some(report) = &report {
            report(event);
        }
    })
}

/// How a session is opened: `FolderPair::connect` in production.
pub type Connect<'a> = &'a dyn Fn(&Resolved, jumelle::SyncOptions) -> io::Result<Session>;

/// The pair's own transport.
pub fn wsl(r: &Resolved, options: jumelle::SyncOptions) -> io::Result<Session> {
    r.pair.connect(r.transport, options)
}

/// Connects once; the reporter starts writing once the session holds the pair lock.
pub fn connect(
    r: &Resolved,
    options: jumelle::SyncOptions,
    reporter: Option<&Reporter>,
    open: Connect<'_>,
) -> io::Result<Session> {
    let session = open(r, options)?;
    if let Some(reporter) = reporter {
        if let Some(file) = session.status_file() {
            reporter.attach(file);
        }
        reporter.connected();
    }
    Ok(session)
}

/// Runs the continuous session of `r` until `control` stops it; returns the final
/// flush's report when [`Control::shutdown`] stopped it. `on_event` sees every event
/// after the reporter did. The reporter is finished (status.json says `running: false`)
/// before the pair lock is released.
pub fn run(
    r: &Resolved,
    watch: &WatchOptions,
    control: &Control,
    show: Option<&Show>,
    reporter: Option<&Reporter>,
    on_event: impl FnMut(&WatchEvent<'_>),
) -> io::Result<Option<SyncReport>> {
    run_with(r, watch, control, show, reporter, &wsl, on_event)
}

/// [`run`] with another way to open the session.
pub fn run_with(
    r: &Resolved,
    watch: &WatchOptions,
    control: &Control,
    show: Option<&Show>,
    reporter: Option<&Reporter>,
    open: Connect<'_>,
    mut on_event: impl FnMut(&WatchEvent<'_>),
) -> io::Result<Option<SyncReport>> {
    if let Some(reporter) = reporter {
        reporter.set_mode(control.mode());
    }
    // `--reset-state` applies to the first connection that opens: a reconnection must not
    // forget what the rounds since then agreed on, but attempts that failed before (WSL
    // still starting) opened nothing. Both share one lock slot, so a reconnection keeps
    // the pair locked (ADR 0011). `--allow-mass-delete` covers the first full round that
    // completes, in whichever connection, within 10 minutes of the first one (ADR 0021):
    // every connection's options share it.
    let base = r.options.clone().keep_pair_lock().allow_mass_delete_once();
    let reset = base.clone();
    let later = base.reset_state(false);
    let mut first = true;
    let result = jumelle::run(
        || {
            let o = if first { &reset } else { &later };
            let session = connect(r, options(o, show, reporter), reporter, open)?;
            first = false;
            Ok(session)
        },
        watch,
        control,
        |event| {
            if let Some(reporter) = reporter {
                reporter.watch_event(&event);
            }
            on_event(&event);
        },
    );
    // While the pair is still locked (the lock slot of `reset` and `later`).
    if let Some(reporter) = reporter {
        reporter.finish();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, SyncArgs};
    use std::{sync::Mutex, time::Duration};

    #[test]
    fn reset_state_waits_for_the_first_connection_that_opens_and_mass_approval_for_one_round() {
        let tmp = tempfile::tempdir().unwrap();
        let toml = tmp.path().join("jumelle.toml");
        let windows = tmp.path().join("w");
        std::fs::write(
            &toml,
            format!(
                "windows = '{}'
linux = '/x'
",
                windows.display()
            ),
        )
        .unwrap();
        let mut r = config::resolve(&SyncArgs {
            config: Some(toml),
            ..SyncArgs::default()
        })
        .unwrap();
        // `--allow-mass-delete` covers one round of a continuous session (ADR 0021).
        r.options = r.options.clone().reset_state(true).allow_mass_delete(true);
        let mut watch = WatchOptions::default();
        watch.poll_interval = Duration::from_millis(100);
        let control = Control::new(jumelle::Mode::TwoWay);
        let seen = Mutex::new(Vec::new());
        let open = |_: &Resolved, o: jumelle::SyncOptions| -> io::Result<Session> {
            let mut seen = seen.lock().unwrap();
            let o = format!("{o:?}");
            assert!(
                o.contains("allow_mass_delete: Once(OnceApproval { left: true"),
                "{o}"
            );
            seen.push(o.contains("reset_state: true"));
            if seen.len() == 2 {
                control.stop();
            }
            // WSL still starting: nothing was opened.
            Err(io::Error::new(io::ErrorKind::NotFound, "cold start"))
        };
        let result = run_with(&r, &watch, &control, None, None, &open, |_| {});
        assert!(matches!(result, Ok(None)), "{result:?}");
        assert_eq!(*seen.lock().unwrap(), [true, true]);
    }
}
