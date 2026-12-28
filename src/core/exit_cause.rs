//! The one table from a job's exit to its cause, and from the cause to its state. Nothing else decides either from an exit
//! code. The cause is kept in the record under [`KEY`].

use crate::core::record::{JobState, JOB_FAULT_EXIT, SETUP_BROKEN_EXIT};

/// The record key that holds [`ExitCause::words`].
pub const KEY: &str = "cause";
/// ssh's exit code for its own errors.
pub const SSH_ERROR: i64 = 255;
/// The code `timeout` exits with.
const TIMEOUT_EXIT: i64 = 124;
/// Linux has signals 1 to 64.
const SIGNALS: i64 = 64;

/// How the manager saw the command end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    /// The command ran to its own end.
    Ran,
    /// The manager stopped it.
    Stopped,
    /// The memory limit killed it.
    OomKilled,
}

/// What is known of a job beside its exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// `--check`, or a recognised check program.
    pub check: bool,
    pub pytest: bool,
    /// An `--on` job: its command is run over ssh.
    pub on: bool,
    /// The log says that the GPU ran out of memory (`run::reason::gpu_out_of_memory`).
    pub gpu_oom: bool,
    pub manager: Manager,
}

impl Facts {
    /// A command that ran to its own end on this machine, with nothing in its log.
    pub const fn ran(check: bool, pytest: bool) -> Facts {
        Facts { check, pytest, on: false, gpu_oom: false, manager: Manager::Ran }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCause {
    Success,
    /// A plain command's non-zero exit.
    Error,
    CheckSaidNo,
    BrokenSetup,
    /// Exit 126 or 127: the program is not runnable or not found.
    CannotRun,
    TimeLimit,
    /// The job tool's own fault.
    JobFault,
    /// Exit 128: git's `fatal`, or a shell's bad `exit` argument.
    Fatal,
    Signal(u8),
    PytestUnfinished,
    SshError,
    GpuOutOfMemory,
    OutOfMemory,
    Stopped,
    /// No row of the table names this exit.
    Unclassified,
}

/// The signal of an exit code as a shell reports it (128 + n), if it is one.
pub fn shell_signal(rc: i64) -> Option<u8> {
    // fallback: a code outside 129 to 192 is no signal, which is the answer
    u8::try_from(rc - 128).ok().filter(|n| (1..=SIGNALS).contains(&i64::from(*n)))
}

/// Whether the shell could not run the program.
pub fn cannot_run(rc: i64) -> bool {
    matches!(rc, 126 | 127)
}

/// The table: the first row that matches wins.
pub fn classify(rc: i64, f: Facts) -> ExitCause {
    use ExitCause::*;
    match f.manager {
        Manager::OomKilled => OutOfMemory,
        Manager::Stopped => Stopped,
        Manager::Ran => match rc {
            0 => Success,
            _ if f.check && (cannot_run(rc) || rc == SETUP_BROKEN_EXIT) => BrokenSetup,
            TIMEOUT_EXIT => TimeLimit,
            JOB_FAULT_EXIT => JobFault,
            126 | 127 => CannotRun,
            _ if f.gpu_oom => GpuOutOfMemory,
            2..=4 if f.pytest => PytestUnfinished,
            128 => Fatal,
            129..=192 => Signal((rc - 128) as u8),
            // a negative code is the signal that ended the command's own process
            -64..=-1 => Signal((-rc) as u8),
            SSH_ERROR if f.on => SshError,
            1..=127 | 193..=254 if f.check => CheckSaidNo,
            1..=127 => Error,
            _ => Unclassified,
        },
    }
}

impl ExitCause {
    pub fn state(self) -> JobState {
        use ExitCause::*;
        match self {
            Success => JobState::Done,
            CheckSaidNo => JobState::CheckNo,
            BrokenSetup => JobState::BadSetup,
            Stopped => JobState::Stopped,
            Error | CannotRun | TimeLimit | JobFault | Fatal | Signal(_) | PytestUnfinished | SshError | GpuOutOfMemory | OutOfMemory | Unclassified => JobState::Failed,
        }
    }

    /// The words the record holds.
    pub fn words(self) -> String {
        use ExitCause::*;
        match self {
            Success => "success",
            Error => "error exit",
            CheckSaidNo => "check said no",
            BrokenSetup => "broken setup",
            CannotRun => "cannot run",
            TimeLimit => "time limit",
            JobFault => "job tool fault",
            Fatal => "fatal (exit 128)",
            Signal(9) => "killed (signal 9)",
            Signal(15) => "terminated (signal 15)",
            Signal(n) => return format!("{} (signal {n})", signal_name(n)),
            PytestUnfinished => "pytest did not finish",
            SshError => "ssh error",
            GpuOutOfMemory => "GPU out of memory",
            OutOfMemory => "out of memory",
            Stopped => "stopped",
            Unclassified => "unclassified",
        }
        .to_string()
    }

    /// Count an exit that no row names. Call once, when the cause is recorded.
    pub fn count_unclassified(self, id: &str, rc: i64) {
        if self == ExitCause::Unclassified {
            crate::core::fallback::used("exit cause", format!("{id}: exit {rc} matches no row of the table"), "`unclassified`");
        }
    }
}

fn signal_name(n: u8) -> &'static str {
    match i32::from(n) {
        libc::SIGHUP => "hung up",
        libc::SIGINT => "interrupted",
        libc::SIGQUIT => "quit",
        libc::SIGILL => "illegal instruction",
        libc::SIGABRT => "aborted",
        libc::SIGBUS => "bus error",
        libc::SIGFPE => "arithmetic error",
        libc::SIGSEGV => "segmentation fault",
        libc::SIGPIPE => "broken pipe",
        // fallback: a signal without a common name is still named by its number
        _ => "ended by a signal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExitCause::*;

    fn facts(check: bool) -> Facts {
        Facts::ran(check, false)
    }

    #[test]
    fn each_code_has_its_row() {
        // expected: the shell's 126, 127 and 128 + n, sysexits' EX_CONFIG (78), timeout's 124, cargo's 101, git's 128
        let rows: [(i64, bool, ExitCause); 24] = [
            (0, false, Success), (0, true, Success), (1, false, Error), (1, true, CheckSaidNo), (101, true, CheckSaidNo), (202, true, CheckSaidNo),
            (78, true, BrokenSetup), (78, false, Error), (126, false, CannotRun), (127, false, CannotRun), (126, true, BrokenSetup), (127, true, BrokenSetup),
            (124, true, TimeLimit), (128, false, Fatal), (129, false, Signal(1)), (137, true, Signal(9)), (143, false, Signal(15)), (192, false, Signal(64)),
            (-15, false, Signal(15)), (193, false, Unclassified), (202, false, Unclassified), (254, false, Unclassified), (255, false, Unclassified), (255, true, Unclassified),
        ];
        for (rc, check, want) in rows {
            assert_eq!(classify(rc, facts(check)), want, "{rc} check={check}");
        }
        for rc in [256, 1000, -65, i64::MIN + 1] {
            assert_eq!(classify(rc, facts(true)), Unclassified, "{rc}");
        }
    }

    #[test]
    fn the_context_rows() {
        assert_eq!(classify(255, Facts { on: true, ..facts(false) }), SshError);
        assert_eq!(classify(255, Facts { on: true, ..facts(true) }), SshError);
        assert_eq!(classify(-15, Facts { manager: Manager::Stopped, ..facts(true) }), Stopped);
        assert_eq!(classify(-9, Facts { manager: Manager::OomKilled, ..facts(true) }), OutOfMemory);
        for rc in [1, 134, -6, 202] {
            assert_eq!(classify(rc, Facts { gpu_oom: true, ..facts(true) }), GpuOutOfMemory, "{rc}");
        }
        assert_eq!(classify(0, Facts { gpu_oom: true, ..facts(true) }), Success, "a run that recovered ended well");
        for rc in [2, 3, 4] {
            assert_eq!(classify(rc, Facts::ran(true, true)), PytestUnfinished);
        }
        assert_eq!(classify(5, Facts::ran(true, true)), CheckSaidNo);
    }

    #[test]
    fn signals_are_named() {
        assert_eq!((Signal(9).words(), Signal(15).words(), Signal(11).words()), ("killed (signal 9)".into(), "terminated (signal 15)".into(), "segmentation fault (signal 11)".into()));
        assert_eq!((shell_signal(128), shell_signal(129), shell_signal(192), shell_signal(193)), (None, Some(1), Some(64), None));
    }

    #[test]
    fn an_unclassified_exit_is_counted() {
        let before = crate::core::fallback::own::count();
        classify(1, facts(false)).count_unclassified("j", 1);
        assert_eq!(crate::core::fallback::own::count(), before);
        classify(222, facts(false)).count_unclassified("j", 222);
        assert_eq!(crate::core::fallback::own::count(), before + 1);
    }
}
