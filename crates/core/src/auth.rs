//! Where a Postgres password comes from, besides the keyring: a command (cloud IAM
//! tokens, password managers) or `~/.pgpass`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long a password command may take; cloud CLIs can be slow on first use.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

type Run = OnceLock<Result<String, String>>;

/// The commands running now. Weak, so a password lasts only as long as someone waits for it.
static RUNNING: LazyLock<Mutex<HashMap<String, Weak<Run>>>> = LazyLock::new(Mutex::default);

/// The password `command` gives, see [`run_password_command`]. Awaitable from any executor.
pub(crate) async fn password_from(command: &str) -> Result<String, String> {
    let command = command.to_string();
    crate::query::RT.spawn_blocking(move || run_password_command(&command)).await.map_err(|e| e.to_string())?
}

/// Runs `command` in the shell; its standard output, without the trailing newline, is the password.
/// Callers that ask while it runs share that run: tabs connecting together ask for one
/// browser login, not one each. A later call runs it again, as tokens expire.
/// Blocking: call off the UI thread.
fn run_password_command(command: &str) -> Result<String, String> {
    let run = {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        running.retain(|_, run| run.strong_count() > 0);
        running.get(command).and_then(Weak::upgrade).unwrap_or_else(|| {
            let run = Arc::new(Run::new());
            running.insert(command.to_string(), Arc::downgrade(&run));
            run
        })
    };
    run.get_or_init(|| run_now(command)).clone()
}

fn run_now(command: &str) -> Result<String, String> {
    let mut child = shell(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Password command: {e}"))?;
    let started = Instant::now();
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if started.elapsed() > COMMAND_TIMEOUT {
            let _ = child.kill();
            return Err(format!("Password command took over {} s.", COMMAND_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Password command failed ({}): {}", out.status, err.trim()));
    }
    let password = String::from_utf8(out.stdout).map_err(|_| "Password command returned invalid text.".to_string())?;
    let password = password.strip_suffix('\n').map(|p| p.strip_suffix('\r').unwrap_or(p)).unwrap_or(&password);
    if password.is_empty() {
        return Err("Password command printed nothing.".into());
    }
    Ok(password.to_string())
}

fn shell(command: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    }
}

/// `$PGPASSFILE`, else `~/.pgpass`.
pub fn pgpass_path() -> PathBuf {
    std::env::var_os("PGPASSFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".pgpass"))
}

/// The password `~/.pgpass` gives for these settings, as libpq reads it: the first
/// `host:port:database:user:password` line that matches, `*` matching anything,
/// `\:` and `\\` escaped. Like libpq, a file others can read is ignored.
pub fn pgpass(path: &Path, host: &str, port: u16, database: &str, user: &str) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).ok()?.permissions().mode() & 0o077 != 0 {
            eprintln!("{} is readable by others, so it's ignored (chmod 600 it).", path.display());
            return None;
        }
    }
    let text = std::fs::read_to_string(path).ok()?;
    let port = port.to_string();
    let wanted = [host, port.as_str(), database, user];
    text.lines().filter(|l| !l.trim_start().starts_with('#')).find_map(|line| {
        let fields = split_escaped(line);
        let [h, p, d, u, password] = <[String; 5]>::try_from(fields).ok()?;
        let matches = [h, p, d, u].iter().zip(wanted).all(|(f, w)| f == "*" || f == w);
        matches.then_some(password)
    })
}

fn split_escaped(line: &str) -> Vec<String> {
    let (mut fields, mut field, mut chars) = (vec![], String::new(), line.chars());
    while let Some(c) = chars.next() {
        match c {
            '\\' => field.extend(chars.next()),
            ':' => fields.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    fields.push(field);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn password_command_output_is_the_password() {
        assert_eq!(run_password_command("echo tok:en").unwrap(), "tok:en");
        assert_eq!(run_password_command("echo  spaced ").unwrap(), " spaced ");
        let failed = run_password_command("echo nope >&2 & exit /b 3").unwrap_err();
        assert!(failed.contains("nope"), "{failed}");
        assert!(run_password_command("exit /b 0").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn password_command_output_is_the_password() {
        assert_eq!(run_password_command("printf 'tok:en\\n'").unwrap(), "tok:en");
        assert_eq!(run_password_command("echo ' spaced '").unwrap(), " spaced ");
        let failed = run_password_command("echo nope >&2; exit 3").unwrap_err();
        assert!(failed.contains("nope"), "{failed}");
        assert!(run_password_command("true").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn callers_at_the_same_time_share_one_run() {
        let log = std::env::temp_dir().join(format!("yadbc-password-runs-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let command = format!("echo ran >> '{}'; sleep 1; echo token", log.display());
        let runs = || std::fs::read_to_string(&log).unwrap().lines().count();
        std::thread::scope(|s| {
            let callers: Vec<_> = (0..10).map(|_| s.spawn(|| run_password_command(&command))).collect();
            for caller in callers {
                assert_eq!(caller.join().unwrap().unwrap(), "token");
            }
        });
        assert_eq!(runs(), 1);
        // Tokens expire, so a later connection asks again.
        run_password_command(&command).unwrap();
        assert_eq!(runs(), 2);
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn pgpass_matches_like_libpq() {
        let dir = std::env::temp_dir().join(format!("yadbc-pgpass-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pgpass");
        std::fs::write(
            &path,
            "# comment\ndb.example.com:5432:app:alice:first\n*:*:*:alice:any\\:host\nlocalhost:5433:*:bob:b\\\\s\nshort:line\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(pgpass(&path, "db.example.com", 5432, "app", "alice").as_deref(), Some("first"));
        assert_eq!(pgpass(&path, "other", 1, "x", "alice").as_deref(), Some("any:host"));
        assert_eq!(pgpass(&path, "localhost", 5433, "x", "bob").as_deref(), Some("b\\s"));
        assert_eq!(pgpass(&path, "localhost", 5432, "x", "bob"), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(pgpass(&path, "db.example.com", 5432, "app", "alice"), None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
