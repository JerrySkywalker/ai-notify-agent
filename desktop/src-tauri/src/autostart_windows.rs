use std::{env, io::ErrorKind};

use anyhow::{Context, Result};
use auto_launch::AutoLaunch;
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE},
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const MINIMIZED: &str = "--minimized";

fn executable_path() -> Result<String> {
    env::current_exe()?
        .into_os_string()
        .into_string()
        .ok()
        .context("the executable path is not valid Unicode")
}

fn quoted_program(program: &str) -> String {
    format!("\"{program}\"")
}

pub fn launcher(name: &str) -> Result<AutoLaunch> {
    Ok(AutoLaunch::new(
        name,
        &quoted_program(&executable_path()?),
        &[MINIMIZED],
    ))
}

fn replacement_for_legacy_entry(program: &str, existing: &str) -> Option<String> {
    existing
        .eq_ignore_ascii_case(&format!("{program} {MINIMIZED}"))
        .then(|| format!("{} {MINIMIZED}", quoted_program(program)))
}

pub fn repair_owned_registration(name: &str) -> Result<()> {
    let program = executable_path()?;
    let key = match RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_SET_VALUE)
    {
        Ok(key) => key,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    match key.get_value::<String, _>(name) {
        Ok(existing) => {
            if let Some(replacement) = replacement_for_legacy_entry(&program, &existing) {
                // Leave the StartupApproved value untouched; Task Manager owns that choice.
                key.set_value(name, &replacement)?;
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_only_the_previous_command_for_this_executable() {
        let program = r"C:\Program Files\AINotify Dev\ainotify-desktop.exe";
        let quoted = r#""C:\Program Files\AINotify Dev\ainotify-desktop.exe" --minimized"#;
        assert_eq!(
            replacement_for_legacy_entry(program, &format!("{program} --minimized")).as_deref(),
            Some(quoted)
        );
        for existing in [
            quoted,
            r"C:\Other\ainotify-desktop.exe --minimized",
            r"C:\Program Files\AINotify Dev\ainotify-desktop.exe --show",
        ] {
            assert_eq!(replacement_for_legacy_entry(program, existing), None);
        }
    }
}
