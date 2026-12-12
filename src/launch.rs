use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use accio_custom::Definition;
use accio_provider::{session, Provider};
use anyhow::{Context, Result};

use crate::tui::Pick;

pub fn run(def: &Definition, args: &[OsString]) -> Result<()> {
    let name = def.name.as_str();
    anyhow::ensure!(
        !def.disabled,
        "'{name}' is disabled - `accio provider enable {name}` first"
    );
    let (profile, continuing, args) = parse_args(args)?;
    let provider: Box<dyn Provider> = match name {
        "claude" => Box::new(accio_claude::session_provider()?),
        "codex" => Box::new(accio_codex::session_provider()?),
        "grok" => Box::new(accio_grok::session_provider()?),
        "gemini" => Box::new(accio_gemini::session_provider()?),
        _ => Box::new(accio_custom::session_provider(def)?),
    };
    anyhow::ensure!(
        !continuing || provider.history().is_some(),
        "accio cannot pick {name} sessions back up yet"
    );
    let named = match profile {
        Some(profile) => {
            let found = provider.accounts().iter().position(|a| a.name == profile);
            Some(found.with_context(|| {
                format!("no {name} profile named '{profile}' - see `accio list`")
            })?)
        }
        None => None,
    };
    let (provider, idx, pick) = match named {
        Some(idx) if !continuing => (provider, idx, None),
        _ => match crate::tui::pick_session(provider, continuing, named)? {
            Some(selection) => selection,
            None => return Ok(()),
        },
    };

    let dir = session_dir(&session_root(name)?)?;
    let prepared = provider.session(idx, &dir).and_then(|mut command| {
        session::mark(&dir, &provider.accounts()[idx].name)?;
        command.args(args);
        if let Some(pick) = &pick {
            provider.pickup(&mut command, Some(&dir), &pick.past, pick.how)?;
        }
        Ok(command)
    });
    let mut command = match prepared {
        Ok(command) => command,
        Err(error) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(error);
        }
    };
    // Replacing accio preserves the terminal, signals and the harness's exact exit status.
    // Keep the private directory so transcripts and refreshed credentials survive exit.
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    let _ = fs::remove_dir_all(&dir);
    Err(error).with_context(|| format!("could not run `{name}` - is it on your PATH?"))
}

// Harness on the live login, resuming a picked session
pub fn live(provider: &dyn Provider, pick: Option<Pick>) -> Result<()> {
    let mut command = provider.live()?;
    if let Some(pick) = &pick {
        provider.pickup(&mut command, None, &pick.past, pick.how)?;
    }
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    Err(error).with_context(|| {
        format!("could not run `{}` - is it on your PATH?", provider.name())
    })
}

// Leading flags are for accio, the rest for the harness
fn parse_args(args: &[OsString]) -> Result<(Option<&str>, bool, &[OsString])> {
    let (mut profile, mut continuing, mut rest) = (None, false, args);
    loop {
        match rest.first().and_then(|a| a.to_str()) {
            Some("--profile") => {
                let name = rest
                    .get(1)
                    .and_then(|a| a.to_str())
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .context(
                        "usage: accio <provider> [-c] [--profile NAME] [--] [HARNESS_ARGS...]",
                    )?;
                profile = Some(name);
                rest = &rest[2..];
            }
            Some("-c" | "--continue") => {
                continuing = true;
                rest = &rest[1..];
            }
            Some("--") => return Ok((profile, continuing, &rest[1..])),
            _ => return Ok((profile, continuing, rest)),
        }
    }
}

fn session_root(provider: &str) -> Result<PathBuf> {
    // Use the same platform config root as saved accio profiles.
    Ok(dirs::config_dir()
        .context("cant determine config dir")?
        .join("accio")
        .join("sessions")
        .join(provider))
}

fn session_dir(root: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    fs::create_dir_all(root)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    for attempt in 0..100 {
        let dir = root.join(format!("{stamp}-{}-{attempt}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("cant create private session directory"),
        }
    }
    anyhow::bail!("cant allocate a unique session directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_after_the_separator_are_passed_through() {
        let args = [
            "--profile",
            "work",
            "--",
            "-p",
            "a prompt with spaces",
            "--model",
            "sonnet",
        ]
        .map(OsString::from);
        let (profile, continuing, forwarded) = parse_args(&args).unwrap();
        assert_eq!((profile, continuing), (Some("work"), false));
        assert_eq!(forwarded, &args[3..]);
        let args = ["--", "--profile", "literal"].map(OsString::from);
        assert_eq!(parse_args(&args).unwrap(), (None, false, &args[1..]));
        assert!(parse_args(&["--profile".into()]).is_err());
        let args = ["-c", "--profile", "work", "--model", "x"].map(OsString::from);
        assert_eq!(parse_args(&args).unwrap(), (Some("work"), true, &args[3..]));
        let args = ["--profile", "work", "--continue"].map(OsString::from);
        assert_eq!(parse_args(&args).unwrap(), (Some("work"), true, &args[3..]));
        let args = ["--", "-c"].map(OsString::from);
        assert_eq!(parse_args(&args).unwrap(), (None, false, &args[1..]));
    }
}
