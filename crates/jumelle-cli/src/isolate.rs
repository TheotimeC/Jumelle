//! `jumelle isolate` (ADR 0024, SPEC §9.1): closes the ways around Jumelle a WSL
//! distribution has by default, the Windows drives under `/mnt` and the start of Windows
//! programs, so what runs there sees of this PC only what is synced. It edits
//! `/etc/wsl.conf` as root, keeps the previous file, and restarts the distribution.

use crate::setup::{self, DriveMounts, Interop, Probe};
use clap::Args;
use jumelle::printable;
use std::{
    io::{self, Write},
    process::Stdio,
};

#[derive(Args)]
pub struct IsolateArgs {
    /// WSL distribution (default: the WSL default, or the only one that is not Docker's).
    #[arg(short, long)]
    distro: Option<String>,
    /// Apply it: write /etc/wsl.conf and restart the distribution, which ends everything
    /// that runs in it. Without this, only shows what would change.
    #[arg(short, long)]
    yes: bool,
    /// Put back the /etc/wsl.conf from before `jumelle isolate`, and restart.
    #[arg(long)]
    undo: bool,
}

/// The previous file, next to the real one: written once, so a second run never replaces
/// it with an isolated file.
const BACKUP: &str = "/etc/wsl.conf.before-jumelle";

/// The settings that isolate a distribution. `mountFsTab` only when `/etc/fstab` mounts a
/// Windows drive: it also turns off that file's other mounts.
fn settings(fstab_mounts_windows: bool) -> Vec<(&'static str, &'static str)> {
    let mut all = vec![("automount", "enabled"), ("interop", "enabled")];
    if fstab_mounts_windows {
        all.push(("automount", "mountFsTab"));
    }
    all
}

/// `conf` with `key = false` in `section`, everything else as it was: every line that sets
/// the key there is replaced (WSL reads the last one), or one is added under the section's
/// first header, or the section at the end.
fn set_false(conf: &str, section: &str, key: &str) -> String {
    let line = format!("{key}=false");
    let mut out: Vec<String> = Vec::new();
    let (mut inside, mut done, mut header) = (false, false, None);
    for text in conf.lines() {
        let bare = text.split(['#', ';']).next().unwrap_or("").trim();
        if let Some(name) = bare.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim().eq_ignore_ascii_case(section);
            out.push(text.to_owned());
            if inside && header.is_none() {
                header = Some(out.len());
            }
            continue;
        }
        let sets = inside
            && bare
                .split_once('=')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key));
        if !sets {
            out.push(text.to_owned());
        } else if !done {
            out.push(line.clone());
            done = true;
        }
    }
    if !done {
        match header {
            Some(at) => out.insert(at, line),
            None => {
                if out.last().is_some_and(|l| !l.trim().is_empty()) {
                    out.push(String::new());
                }
                out.push(format!("[{section}]"));
                out.push(line);
            }
        }
    }
    out.join("\n") + "\n"
}

/// Runs a fixed script as root in the distribution, `input` on its standard input.
fn as_root(distro: &str, script: &str, input: &str) -> io::Result<()> {
    let mut child = std::process::Command::new("wsl.exe")
        .args(["--distribution", distro, "--user", "root", "--exec"])
        .args(["/bin/sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no stdin"))?
        .write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    if out.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "/etc/wsl.conf of {distro} was not changed: {}",
        setup::failure_text(&out)
    )))
}

fn probe(distro: &str) -> io::Result<String> {
    let out = setup::wsl(distro)
        .args(["/bin/sh", "-c", setup::SECURITY_PROBE])
        .output()?;
    if out.status.success() {
        Ok(setup::text(&out.stdout))
    } else {
        Err(io::Error::other(format!(
            "WSL cannot start {distro}: {}",
            setup::failure_text(&out)
        )))
    }
}

fn restart(distro: &str) -> io::Result<()> {
    let out = std::process::Command::new("wsl.exe")
        .args(["--terminate", distro])
        .stdin(Stdio::null())
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "/etc/wsl.conf is changed but {distro} did not restart ({}): run `wsl --shutdown`",
            setup::failure_text(&out)
        )))
    }
}

/// How a program in WSL can reach this PC outside the synced folders, one line each;
/// empty when no way is known. Advice: root in the distribution can lie.
///
/// What Docker's containers mount is apart ([`setup::docker_mounts`]): `wsl.conf` does not
/// close it.
pub fn openings(probe: &Probe) -> Vec<String> {
    let mut open = Vec::new();
    match setup::drive_mounts(probe) {
        DriveMounts::None => {}
        DriveMounts::Mounted { mounts, .. } => open.push(format!(
            "reads and writes your Windows files: {}",
            setup::describe_mounts(&mounts)
        )),
        DriveMounts::AtNextStart => {
            open.push("reads and writes your Windows files from the next start".to_owned())
        }
    }
    if setup::interop(probe) != Interop::Disabled {
        open.push("starts Windows programs (cmd.exe, powershell.exe) as you".to_owned());
    }
    open
}

pub fn run(args: &IsolateArgs) -> io::Result<u8> {
    let distro = crate::up::pick_distro(args.distro.as_deref())?;
    if args.undo {
        if !args.yes {
            println!(
                "would put back {BACKUP} as /etc/wsl.conf in {distro} and restart it (this ends \
                 everything that runs there). Run `jumelle isolate --undo --yes` to do it"
            );
            return Ok(0);
        }
        as_root(
            &distro,
            &format!(
                r#"[ -e {BACKUP} ] || {{ echo "{BACKUP} does not exist: jumelle isolate did not run here" >&2; exit 1; }}; mv -f {BACKUP} /etc/wsl.conf"#
            ),
            "",
        )?;
        restart(&distro)?;
        println!("{distro} is as it was before `jumelle isolate`");
        return Ok(0);
    }

    let said = probe(&distro)?;
    let before = Probe::split(&said);
    let open = openings(&before);
    if !open.is_empty() {
        println!("in {distro}, any program now:");
        for line in &open {
            println!("  {}", printable(line));
        }
        let wanted = settings(!setup::windows_mounts(before.fstab).is_empty());
        if !args.yes {
            println!("`jumelle isolate --yes` would set in /etc/wsl.conf (the old file is kept):");
            for (section, key) in &wanted {
                println!("  [{section}] {key}=false");
            }
            println!(
                "and restart {distro}, which ends everything that runs there. Afterwards /mnt/c, \
                 `code .`, `explorer.exe` and links to /mnt/c no longer work there; synced \
                 folders do. `jumelle isolate --undo` takes it back"
            );
            return Ok(1);
        }
        // The probe ends the file with a line end of its own.
        let mut conf = before.wsl_conf.trim_end().to_owned();
        for (section, key) in &wanted {
            conf = set_false(&conf, section, key);
        }
        as_root(
            &distro,
            &format!(
                r#"set -e; f=/etc/wsl.conf; t="$f.jumelle-new"; cat > "$t"; [ -s "$t" ]; chmod 644 "$t"; if [ ! -e {BACKUP} ]; then if [ -e "$f" ]; then cp -p "$f" {BACKUP}; else : > {BACKUP}; fi; fi; mv -f "$t" "$f""#
            ),
            &conf,
        )?;
        restart(&distro)?;
    } else if args.yes {
        println!("{distro} is isolated already");
    }

    // What holds now, measured, not assumed.
    let said = probe(&distro)?;
    let after = Probe::split(&said);
    let still = openings(&after);
    for line in &still {
        println!("still open: any program there {}", printable(line));
    }
    let docker = setup::docker_mounts(&after);
    if docker > 0 {
        println!(
            "still open: {docker} Windows file(s) or folder(s) that Docker containers mount \
             (/mnt/wsl/docker-desktop-bind-mounts). Remove those containers and restart Docker \
             Desktop to close them"
        );
    }
    let why = setup::privileges(&after).unwrap_or_default();
    if !why.is_empty() {
        println!(
            "still open: the default user of {distro} {}, so it can mount C:\\ again. Run agents \
             as another user, without sudo and Docker rights (`sudo adduser agent`), or take \
             these rights away",
            printable(&why.join(", "))
        );
    }
    if still.is_empty() && why.is_empty() && docker == 0 {
        println!("ok: programs in {distro} see of this PC only the synced folders");
        return Ok(0);
    }
    if still.is_empty() {
        println!("closed: no Windows drive and no Windows program in {distro}");
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_is_replaced_added_to_its_section_or_added_with_it() {
        let conf = "[boot]\nsystemd=true\n\n[Automount]\nroot = /mnt\n Enabled = true # on\nenabled=true\n[user]\ndefault=me\n";
        assert_eq!(
            set_false(conf, "automount", "enabled"),
            "[boot]\nsystemd=true\n\n[Automount]\nroot = /mnt\nenabled=false\n[user]\ndefault=me\n"
        );
        // Another section's `enabled` and a commented-out line are not the setting.
        assert_eq!(
            set_false(
                "[automount]\nenabled=true\n[interop]\n# enabled=true\n",
                "interop",
                "enabled"
            ),
            "[automount]\nenabled=true\n[interop]\nenabled=false\n# enabled=true\n"
        );
        assert_eq!(
            set_false("[boot]\nsystemd=true\n", "interop", "enabled"),
            "[boot]\nsystemd=true\n\n[interop]\nenabled=false\n"
        );
        assert_eq!(
            set_false("", "interop", "enabled"),
            "[interop]\nenabled=false\n"
        );
    }

    /// What `isolate` writes is what the checks of `doctor` read as isolated.
    #[test]
    fn the_result_has_no_opening_left() {
        let mark = "@@jumelle-probe@@";
        let conf = "[boot]\nsystemd=true\n[interop]\nenabled=true\nappendWindowsPath=true\n";
        let fstab = "C: /mnt/c drvfs defaults 0 0\n";
        let judge = |conf: &str| {
            openings(&Probe::split(&format!(
                "{conf}{mark}\n{mark}\n{mark}\n{fstab}{mark}\nuid=1000\ngroups=me\n"
            )))
        };
        assert_eq!(judge(conf).len(), 2);
        let mut isolated = conf.to_owned();
        for (section, key) in settings(true) {
            isolated = set_false(&isolated, section, key);
        }
        assert_eq!(judge(&isolated), Vec::<String>::new(), "{isolated}");
        // Applying it twice changes nothing.
        let mut again = isolated.clone();
        for (section, key) in settings(true) {
            again = set_false(&again, section, key);
        }
        assert_eq!(again, isolated);
    }
}
