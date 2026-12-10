//! Small native messaging entry point. No shell, dependencies, or credentials.
use std::{env, fs::File, io::{self, Read}, path::Path, process::{Command, ExitCode}};

const MAX_CONFIG: u64 = 65536;

fn launch() -> io::Result<bool> {
    let exe = env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| io::Error::other("Missing launcher directory"))?;
    let mut bytes = Vec::new();
    File::open(dir.join("launch.args"))?.take(MAX_CONFIG + 1).read_to_end(&mut bytes)?;
    let invalid = || io::Error::other("Invalid capture launcher configuration or origin");
    if bytes.len() as u64 > MAX_CONFIG { return Err(invalid()); }
    let config = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let fields: Vec<_> = config.split('\0').collect();
    let [python, bridge, project, settings, extension] = fields.as_slice() else { return Err(invalid()); };
    if ![python, bridge, project, settings].iter().all(|p| Path::new(p).is_absolute())
        || extension.len() != 32 || !extension.bytes().all(|c| (b'a'..=b'p').contains(&c)) {
        return Err(invalid());
    }
    let expected = format!("chrome-extension://{extension}/");
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(expected.as_ref()) { return Err(invalid()); }
    if let Some(window) = args.next() {
        let valid = window.to_str().and_then(|s| s.strip_prefix("--parent-window="))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !valid || args.next().is_some() { return Err(invalid()); }
    }
    let mut command = Command::new(python);
    command.arg("-I").arg(dir.join("native_host.py"))
        .args(["--executable", bridge, "--project", project, "--config", settings,
               "--extension-id", extension, "--", &expected]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    Ok(command.status()?.success())
}

fn main() -> ExitCode {
    match launch() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
