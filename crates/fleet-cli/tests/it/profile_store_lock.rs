//! Store lock across processes: a second process is refused while the first holds the
//! `flock`, and succeeds once the holder is killed.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use fleet_cli::profile_store::{Store, StoreError, resolve_store_root};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ROOT_VAR: &str = "FLEET_TEST_LOCK_HOLDER_ROOT";
const READY: &str = "fleet-store-lock-holder-ready";
const OUTER: Duration = Duration::from_secs(30);
const HOLD: Duration = Duration::from_secs(600);

fn open(root: &Path) -> Result<Store, Box<dyn std::error::Error>> {
    let root = resolve_store_root(Some(root), None, None, root, root)?;
    Ok(Store::open(&root)?)
}

/// Not a test of its own: the child process re-enters this binary here, takes the lock,
/// reports it on stdout and sleeps until killed.
#[test]
#[ignore = "runs only as the lock-holding child of a_second_process_is_refused_until_the_holder_is_killed"]
fn lock_holder() -> TestResult {
    let Some(root) = std::env::var_os(ROOT_VAR) else {
        return Ok(());
    };
    let store = open(Path::new(&root))?;
    let _lock = store.lock()?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{READY}")?;
    out.flush()?;
    drop(out);
    std::thread::sleep(HOLD);
    Ok(())
}

struct Holder(Child);

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_holder(root: &Path) -> Result<Holder, Box<dyn std::error::Error>> {
    let (_, module) = module_path!()
        .split_once("::")
        .ok_or("module path has no crate")?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            &format!("{module}::lock_holder"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROOT_VAR, root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(Holder(child))
}

fn wait_ready(holder: &mut Holder) -> TestResult {
    let stdout = holder.0.stdout.take().ok_or("holder stdout missing")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let ready = BufReader::new(stdout)
            .lines()
            .take(64)
            .map_while(Result::ok)
            .any(|line| line.contains(READY));
        let _ = tx.send(ready);
    });
    match rx.recv_timeout(OUTER) {
        Ok(true) => Ok(()),
        Ok(false) => Err("holder exited without taking the lock".into()),
        Err(_) => Err("holder did not report the lock in time".into()),
    }
}

#[test]
fn a_second_process_is_refused_until_the_holder_is_killed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    drop(store.lock()?);

    let mut holder = spawn_holder(dir.path())?;
    wait_ready(&mut holder)?;
    assert_eq!(store.lock().err(), Some(StoreError::LockHeld));
    assert!(holder.0.try_wait()?.is_none());

    holder.0.kill()?;
    holder.0.wait()?;

    let deadline = Instant::now() + OUTER;
    loop {
        match store.lock() {
            Ok(lock) => {
                drop(lock);
                break;
            }
            Err(StoreError::LockHeld) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
