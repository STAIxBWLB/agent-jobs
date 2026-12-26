//! dot starts the admitted command in its own process group. That command,
//! not the outer launcher, owns the receipt and enforces the payload deadline.
use super::*;
use std::io::{Read, Write};
use std::process::{Command, Stdio};

pub(super) type Ticket = [u8; 32];

// Only the digest goes into the receipt. The one-use ticket travels through
// stdin to the admitted supervisor, never through argv or the environment.
pub(super) fn issue(receipt: &mut Receipt, scheduler: &Scheduler, id: &str) -> Result<Ticket> {
    let mut ticket = [0; 32];
    getrandom::fill(&mut ticket).map_err(|_| anyhow::anyhow!("cannot issue admission ticket"))?;
    receipt.run_id = binding(receipt, &ticket, scheduler, id)?;
    Ok(ticket)
}

fn binding(r: &Receipt, ticket: &Ticket, scheduler: &Scheduler, id: &str) -> Result<String> {
    digest(&(
        &r.owner,
        ticket,
        scheduler.for_id(id),
        scheduler.for_id("guard"),
    ))
}

// What the admitted supervisor could not store. The wrapper shares its stdout
// and can read the run ID, so the ticket proves who wrote the record. That is
// no defense against a wrapper that reads the ticket it passes on.
#[derive(Serialize, Deserialize)]
struct Fault {
    proof: String,
    // Names the receipt, because the launcher may have no other text to show.
    error: String,
    // The final receipt is stored, only an earlier write failed.
    stored: bool,
}

impl Fault {
    /// The launcher reads this line. The supervisor has nobody else to tell.
    fn report(ticket: &Ticket, error: &anyhow::Error, stored: bool) {
        let error = format!("{error:#}");
        let line = Self::prove(ticket, &error, stored).and_then(|proof| {
            Ok(serde_json::to_string(&Fault {
                proof,
                error,
                stored,
            })?)
        });
        if let Ok(line) = line {
            let _ = writeln!(std::io::stdout(), "{line}");
        }
    }

    fn prove(ticket: &Ticket, error: &str, stored: bool) -> Result<String> {
        digest(&("fault", ticket, error, stored))
    }

    /// Find the supervisor's record among the lines of the wrapper.
    fn find(output: &[u8], ticket: &Ticket) -> Option<Self> {
        output
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Self>(line).ok())
            .find(|fault| {
                Self::prove(ticket, &fault.error, fault.stored)
                    .is_ok_and(|proof| proof == fault.proof)
            })
    }
}

enum Admission {
    Deferred,
    Faulted(Fault),
    Ended,
}

fn admit(root: &Path, id: &str, ticket: Ticket, timed: bool) -> Result<Admission> {
    let (read, mut write) = std::io::pipe()?;
    write.write_all(&ticket)?;
    drop(write);
    let mut dot = Command::new(crate::child::tool_path("dot", false)?)
        .current_dir(root)
        .args(["admit", "--json", "--wait", "0s", "--"])
        .arg(std::env::current_exe()?)
        .arg("--workspace")
        .arg(root)
        .args(["supervise", "--", id])
        .stdin(read)
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut pipe = dot.stdout.take().unwrap();
    let mut output = Vec::new();
    let status = std::thread::scope(|scope| -> std::io::Result<_> {
        // Drain concurrently so even a large diagnostic cannot block forwarding.
        let reader = scope.spawn(|| pipe.read_to_end(&mut output));
        #[cfg(unix)]
        if timed {
            // A signal during spawn is already pending. Only signal an
            // unreaped dot, which forwards to the admitted supervisor group.
            while dot.try_wait()?.is_none() {
                let signal = crate::child::pending_signal();
                if signal != 0 {
                    // SAFETY: this thread alone reaps the direct child.
                    unsafe { libc::kill(dot.id() as libc::pid_t, signal) };
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let status = dot.wait()?;
        reader.join().expect("admission reader panicked")?;
        Ok(status)
    })?;
    // dot also exits 75 for a payload exit of 75. Only a real deferral
    // produces this stdout record. Never echo diagnostics or wrapper output.
    if status.code() == Some(75)
        && serde_json::from_slice::<serde_json::Value>(&output)
            .is_ok_and(|v| v["outcome"] == "deferred")
    {
        return Ok(Admission::Deferred);
    }
    Ok(Fault::find(&output, &ticket).map_or(Admission::Ended, Admission::Faulted))
}

pub(super) fn launch(
    root: &Path,
    id: &str,
    r: Receipt,
    ticket: Ticket,
    timed: bool,
) -> Result<Receipt> {
    let admission = admit(root, id, ticket, timed);
    let (deferred, fault) = match admission {
        Ok(Admission::Deferred) => (true, None),
        Ok(Admission::Faulted(fault)) => (false, Some(fault)),
        Ok(Admission::Ended) | Err(_) => (false, None),
    };
    // Settle under the lock and report afterwards. A caller that does not read
    // stderr must not hold up the workspace or leave the admission open.
    let mut note = false;
    let result = settle(root, id, r, deferred, fault.as_ref(), &mut note);
    if let Some(fault) = fault.filter(|_| note) {
        crate::child::note(id, &fault.error);
    }
    result
}

/// Return the stored result, or store one when no supervisor took over. `note`
/// tells whether the caller has to report the fault, because no error names it.
fn settle(
    root: &Path,
    id: &str,
    mut r: Receipt,
    deferred: bool,
    fault: Option<&Fault>,
    note: &mut bool,
) -> Result<Receipt> {
    // Without a supervisor this process stores the result. The ID has to be in
    // the error, because no receipt is printed. A fault names it already.
    let unstored = unstored(&r.run_id);
    let read = Workspace::lock(root).and_then(|lock| {
        let ledger = lock.ledger()?;
        let row = ledger.rows(id).iter().find(|row| row.run_id == r.run_id);
        let row = row.context("admission receipt missing")?.clone();
        Ok((lock, row))
    });
    let (lock, row) = match (read, fault) {
        (Ok(read), _) => read,
        (Err(error), Some(fault)) => anyhow::bail!("{}. {error:#}", fault.error),
        (Err(error), None) => return Err(error.context(unstored)),
    };
    // Only the ledger tells whether a supervisor took the run over. It reports a
    // fault also when it could not.
    let ours = row.process_outcome == Outcome::Admitted && row.owner == r.owner;
    if let Some(fault) = fault {
        ensure!(fault.stored || ours, "{}", fault.error);
        // The stored receipt still gives the result of the run.
        *note = true;
    }
    if row.finished_at.is_some() && row.ledger_recorded {
        return Ok(row);
    }
    // A lost wrapper cannot publish over a supervisor or its live payload.
    ensure!(
        ours,
        "admitted supervisor interrupted, check status and job logs, see receipt {}",
        r.run_id
    );
    r.finished_at = Some(now());
    if deferred {
        r.process_outcome = Outcome::Deferred;
        r.exit_code = Some(75);
        r.guidance = Some(match r.source {
            Source::Manual => "Manual run deferred. The payload did not start.",
            Source::Calendar | Source::Recovery => {
                "Run deferred. This fire will not be retried automatically. You can run the job manually."
            }
        });
    } else {
        r.process_outcome = Outcome::Failed;
        r.guidance = Some(concat!(
            "Payload not started. Check that dot is installed and on the PATH ",
            "the scheduler gives ajob, then run 'dot admit status'. ",
            "Check for changes to the job declaration or registration."
        ));
    }
    lock.publish(id, &mut r)
        .context("cannot publish terminal receipt")
        .context(unstored)?;
    Ok(r)
}

/// Run an admitted job and tell whether its last receipt was stored.
pub(super) fn track(
    root: &Path,
    job: &Job,
    r: Receipt,
    mut publish: impl FnMut(&mut Receipt) -> Result<()>,
) -> (Result<Receipt>, bool) {
    let mut stored = false;
    let result = run_admitted(root, job, r, |receipt| {
        let write = publish(receipt);
        stored = write.is_ok();
        write
    });
    (result, stored)
}

#[doc(hidden)]
pub fn supervise(root: &Path, id: &str) -> Result<u8> {
    let mut ticket = [0u8; 32];
    std::io::stdin().read_exact(&mut ticket)?;
    let lock = Workspace::lock(root)?;
    lock.check_recovery()?;
    let state = lock.snapshot()?;
    let job = state.jobs.get(id).context("missing admitted job")?;
    let mut r = state
        .ledger
        .rows(id)
        .iter()
        .find(|r| {
            r.process_outcome == Outcome::Admitted
                && binding(r, &ticket, &state.scheduler, id).is_ok_and(|key| key == r.run_id)
        })
        .context("no matching admission")?
        .clone();
    ensure!(
        job.heavy == Some(true)
            && state.hold(job).is_none()
            && digest(job)? == r.job_revision
            && r.owner.as_ref().is_some_and(Identity::possibly_live),
        "admission changed"
    );
    r.owner = Some(Identity::read(std::process::id()).context("missing supervisor identity")?);
    // The ledger can name this process although the write reports an error. The
    // launcher then has no other way to learn the cause.
    lock.publish(id, &mut r)
        .with_context(|| format!("the supervisor cannot take over, see receipt {}", r.run_id))
        .inspect_err(|error| Fault::report(&ticket, error, false))?;
    let root = lock.root().to_path_buf();
    drop(lock);
    let result = crate::child::with_termination(id, job.needs_supervision(), || {
        let (result, stored) = track(&root, job, r, |receipt| {
            Workspace::lock(&root)?.publish(id, receipt)
        });
        result.inspect_err(|error| Fault::report(&ticket, error, stored))
    })?;
    Ok(result
        .exit_code
        .and_then(|n| u8::try_from(n).ok())
        .unwrap_or(1))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_the_supervisor_fault_decides_whether_the_result_is_stored() {
        let mut jobs: Jobs =
            serde_json::from_str(include_str!("../../../../tests/fixtures/jobs.json")).unwrap();
        let job = jobs.jobs.remove(0);
        let temp = tempfile::tempdir().unwrap();
        let admitted = Receipt::new(&job, Source::Manual).unwrap();
        let mut row = admitted.clone();
        // The supervisor owns the finished row. The last sync can fail although
        // the ledger already shows it.
        row.owner.as_mut().unwrap().start = "1:0".into();
        row.process_outcome = Outcome::Exited;
        row.exit_code = Some(1);
        row.finished_at = Some(now());
        row.ledger_recorded = true;
        let ledger = Ledger(BTreeMap::from([(job.id.clone(), vec![row])]));
        Workspace::lock(temp.path())
            .unwrap()
            .save(LEDGER, &ledger)
            .unwrap();

        let ticket = [7; 32];
        let line = |ticket, error: &str, stored| {
            let proof = Fault::prove(ticket, error, stored).unwrap();
            let error = error.into();
            serde_json::to_string(&Fault {
                proof,
                error,
                stored,
            })
            .unwrap()
        };
        let forged = line(&[8; 32], "forged", false);
        let altered = line(&ticket, "sync failed", true).replace("true", "false");
        let settle = |output: String| {
            let fault = Fault::find(output.as_bytes(), &ticket);
            let mut note = false;
            let row = admitted.clone();
            let result = settle(temp.path(), &job.id, row, false, fault.as_ref(), &mut note);
            (result.map(|r| r.exit_code).map_err(|e| e.to_string()), note)
        };
        let unstored = line(&ticket, "sync failed", false);
        for output in [
            format!("{forged}\n{altered}\n{unstored}\n"),
            format!("{unstored}\n{altered}\n{forged}\n"),
        ] {
            assert_eq!(settle(output), (Err("sync failed".into()), false));
        }
        assert_eq!(
            settle(format!("{forged}\n{altered}\n")),
            (Ok(Some(1)), false)
        );
        let stored = line(&ticket, "earlier write failed", true);
        assert_eq!(settle(format!("{forged}\n{stored}\n")), (Ok(Some(1)), true));
    }
}
