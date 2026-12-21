//! The canary process: dispatch the invocation, serve one bounded reactor turn
//! at a time, and exit through the closed [`ExitCode`] contract or the health
//! probe's own status.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::Instant;

use mio::net::TcpListener;

use canary::config::{ConfigError, RuntimePlan};
use canary::exit::ExitCode;
use canary::http::ResponsePlan;
use canary::log::sink::{self, DrainBudget, FLUSH_DEADLINE, NonblockingStdout};
use canary::log::{LogQueue, LogQueueError, QueueOutcome, Record};
use canary::probe::{self, Invocation, ProbeOutcome};
use canary::serve::{Reactor, ServeError, ShutdownReport, ShutdownSignals, TurnOutcome, TurnWait};

/// The one-line diagnostic an invocation the process does not implement earns.
const USAGE: &str = "usage: canary [--health-check]";

/// A startup failure whose exact report and exit code `run` owns.
enum StartupError {
    /// The runtime plan rejected its configuration.
    Plan(ConfigError),
    /// The shutdown self-pipe or signal handlers could not be installed.
    Signals(io::Error),
    /// The fixed log queue could not be reserved.
    Queue(LogQueueError),
    /// Standard output could not be switched to nonblocking mode.
    Stdout(io::Error),
    /// The listener could not bind `address`.
    Bind {
        /// The address the listener was asked to bind.
        address: SocketAddr,
        /// The operating-system bind or nonblocking error.
        error: io::Error,
    },
    /// The bound listener address could not be read.
    LocalAddr(io::Error),
    /// The reactor could not register its sources.
    Reactor(ServeError),
}

impl StartupError {
    /// The process status this startup failure reports.
    const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Plan(_) | Self::Stdout(_) | Self::Bind { .. } => ExitCode::Config,
            Self::Signals(_) | Self::Queue(_) | Self::LocalAddr(_) | Self::Reactor(_) => {
                ExitCode::Software
            }
        }
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(error) => write!(formatter, "{error}"),
            Self::Signals(error) => {
                write!(formatter, "cannot install the shutdown signals: {error}")
            }
            Self::Queue(error) => write!(formatter, "cannot reserve the log queue: {error}"),
            Self::Stdout(error) => write!(formatter, "cannot prepare standard output: {error}"),
            Self::Bind { address, error } => write!(formatter, "cannot bind {address}: {error}"),
            Self::LocalAddr(error) => write!(formatter, "cannot read the bound address: {error}"),
            Self::Reactor(error) => write!(formatter, "{error}"),
        }
    }
}

/// Dispatches the invocation before any boot work and exits with its status.
///
/// [`Invocation::HealthCheck`] runs only the probe: no signal handler, log
/// store, or listener exists, and the probe's zero/one contract supplies the
/// status. [`Invocation::Reject`] is a configuration error. Serving is the only
/// path that boots the runtime.
fn main() {
    std::process::exit(process_status(Invocation::parse(
        std::env::args_os().skip(1),
    )));
}

/// The process status `invocation` asks for.
fn process_status(invocation: Invocation) -> i32 {
    match invocation {
        Invocation::Serve => run().code(),
        Invocation::HealthCheck => {
            let outcome = probe::run();
            if let ProbeOutcome::Unhealthy(failure) = outcome {
                eprintln!("canary: health check: {failure}");
            }
            outcome.code()
        }
        Invocation::Reject => failed(USAGE, ExitCode::Config).code(),
    }
}

/// Assembles the runtime plan, serves turns until shutdown, and reports the
/// outcome as an exit code.
///
/// The process exits 0 after a requested shutdown, whatever the final flush
/// managed; 78 when the runtime configuration, the bind, or standard output is
/// rejected at startup; and 70 when a signal, queue, or reactor step fails
/// internally. [`ExitCode`] owns the numeric values.
fn run() -> ExitCode {
    let plan = match RuntimePlan::from_env() {
        Ok(plan) => plan,
        Err(error) => return fail_startup(StartupError::Plan(error)),
    };

    let signals = match ShutdownSignals::install() {
        Ok(signals) => signals,
        Err(error) => return fail_startup(StartupError::Signals(error)),
    };

    let mut store = match LogQueue::new() {
        Ok(store) => store,
        Err(error) => return fail_startup(StartupError::Queue(error)),
    };

    let mut sink = match NonblockingStdout::open() {
        Ok(sink) => sink,
        Err(error) => return fail_startup(StartupError::Stdout(error)),
    };

    let address = SocketAddr::from(([0, 0, 0, 0], plan.listen.port()));
    let listener = match bind_listener(address) {
        Ok(listener) => listener,
        Err(error) => return fail_startup(StartupError::Bind { address, error }),
    };
    let bind = match listener.local_addr() {
        Ok(bind) => bind,
        Err(error) => return fail_startup(StartupError::LocalAddr(error)),
    };

    let _ = store.enqueue(plan.filter, Record::Startup { bind });
    let _ = sink::drain_until(
        &mut store,
        &mut sink,
        DrainBudget::DEFAULT,
        Instant::now() + FLUSH_DEADLINE,
    );
    if let Some(notice) = plan.notice {
        let _ = store.enqueue(plan.filter, notice);
        let _ = sink::drain(&mut store, &mut sink, DrainBudget::DEFAULT);
    }

    let mut reactor = match Reactor::new(
        listener,
        signals,
        ResponsePlan::new(env!("CARGO_PKG_VERSION")),
    ) {
        Ok(reactor) => reactor,
        Err(error) => return fail_startup(StartupError::Reactor(error)),
    };

    loop {
        let before = Instant::now();
        if let Err(error) = reactor.wait(before, TurnWait::UntilDeadline) {
            return failed(error, ExitCode::Software);
        }
        match reactor.turn(&mut store, plan.filter, &mut sink, Instant::now()) {
            Ok(TurnOutcome::ShuttingDown) => break,
            Ok(TurnOutcome::Idle | TurnOutcome::Progress) => {}
            Err(error) => return failed(error, ExitCode::Software),
        }
    }

    let report = reactor.shutdown(&mut store, plan.filter, &mut sink, Instant::now());
    if shutdown_flush_incomplete(&report, &store) {
        eprintln!(
            "canary: shutdown flush incomplete: record={:?} drain={:?} leftover={}",
            report.final_record,
            report.drain,
            store.len()
        );
    }
    ExitCode::Success
}

/// Whether the final flush lost a record rather than merely filtered one.
///
/// The flush is incomplete when the final [`Record::Shutdown`] was
/// [`QueueOutcome::Dropped`], or when the bounded drain left records queued. A
/// [`QueueOutcome::Queued`] or [`QueueOutcome::Filtered`] record over an empty
/// queue lost nothing: the filter is the operator's own choice, and an empty
/// queue means every queued record reached the sink.
const fn shutdown_flush_incomplete(report: &ShutdownReport, store: &LogQueue) -> bool {
    matches!(report.final_record, QueueOutcome::Dropped) || !store.is_empty()
}

/// Binds `address` as a nonblocking listener the reactor can own.
///
/// # Errors
///
/// Returns the operating system error when the address cannot be bound or
/// switched to nonblocking mode.
fn bind_listener(address: SocketAddr) -> io::Result<TcpListener> {
    let listener = std::net::TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    Ok(TcpListener::from_std(listener))
}

/// Reports `message` to standard error and returns `code`.
fn failed(message: impl fmt::Display, code: ExitCode) -> ExitCode {
    eprintln!("canary: {message}");
    code
}

/// Reports a startup failure through [`failed`] with its mapped exit code.
fn fail_startup(error: StartupError) -> ExitCode {
    let code = error.exit_code();
    failed(error, code)
}

#[cfg(test)]
mod tests {
    use super::{StartupError, shutdown_flush_incomplete};
    use canary::config::ConfigError;
    use canary::exit::ExitCode;
    use canary::log::sink::DrainOutcome;
    use canary::log::{Counters, LogFilter, LogQueue, LogQueueError, QueueOutcome, Record};
    use canary::port::PortError;
    use canary::serve::{ServeError, ShutdownReport};
    use std::io::{self, ErrorKind};
    use std::net::SocketAddr;

    #[test]
    fn startup_errors_keep_exact_display_and_exit_codes() {
        let address = "0.0.0.0:8080".parse::<SocketAddr>().unwrap();
        let cases = [
            (
                StartupError::Plan(ConfigError::Port(PortError::Missing)),
                "PORT: PORT is not set",
                ExitCode::Config,
                78,
            ),
            (
                StartupError::Signals(io::Error::other("signal detail")),
                "cannot install the shutdown signals: signal detail",
                ExitCode::Software,
                70,
            ),
            (
                StartupError::Queue(LogQueueError::Reserve),
                "cannot reserve the log queue: the fixed log queue buffer could not be reserved",
                ExitCode::Software,
                70,
            ),
            (
                StartupError::Stdout(io::Error::other("stdout detail")),
                "cannot prepare standard output: stdout detail",
                ExitCode::Config,
                78,
            ),
            (
                StartupError::Bind {
                    address,
                    error: io::Error::other("bind detail"),
                },
                "cannot bind 0.0.0.0:8080: bind detail",
                ExitCode::Config,
                78,
            ),
            (
                StartupError::LocalAddr(io::Error::other("bound detail")),
                "cannot read the bound address: bound detail",
                ExitCode::Software,
                70,
            ),
            (
                StartupError::Reactor(ServeError::Poll(ErrorKind::WouldBlock)),
                "reactor poll failed: WouldBlock",
                ExitCode::Software,
                70,
            ),
        ];
        for (error, message, code, status) in cases {
            assert_eq!(error.to_string(), message);
            assert_eq!(error.exit_code(), code);
            assert_eq!(error.exit_code().code(), status);
        }
    }

    fn report(final_record: QueueOutcome) -> ShutdownReport {
        ShutdownReport {
            final_record,
            drain: DrainOutcome::Idle,
        }
    }

    fn store_with_one_record() -> LogQueue {
        let mut store = LogQueue::new().unwrap();
        let record = Record::Tick(Counters {
            served: 0,
            rejected: 0,
            dropped: 0,
        });
        assert_eq!(store.enqueue(LogFilter::Info, record), QueueOutcome::Queued);
        store
    }

    #[test]
    fn a_queued_record_over_an_empty_queue_is_a_complete_flush() {
        assert!(!shutdown_flush_incomplete(
            &report(QueueOutcome::Queued),
            &LogQueue::new().unwrap()
        ));
    }

    #[test]
    fn a_filtered_record_over_an_empty_queue_is_a_complete_flush() {
        assert!(!shutdown_flush_incomplete(
            &report(QueueOutcome::Filtered),
            &LogQueue::new().unwrap()
        ));
    }

    #[test]
    fn a_dropped_record_is_an_incomplete_flush() {
        assert!(shutdown_flush_incomplete(
            &report(QueueOutcome::Dropped),
            &LogQueue::new().unwrap()
        ));
    }

    #[test]
    fn a_record_left_queued_is_an_incomplete_flush() {
        for record in [QueueOutcome::Queued, QueueOutcome::Filtered] {
            assert!(
                shutdown_flush_incomplete(&report(record), &store_with_one_record()),
                "record {record:?}"
            );
        }
    }
}
