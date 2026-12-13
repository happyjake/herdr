use super::*;
use std::sync::{mpsc, Mutex};

static SIGNAL_TEST: Mutex<()> = Mutex::new(());

extern "C" fn interrupt_read(_: libc::c_int) {}

struct RestoreSignal(libc::sigaction);

impl Drop for RestoreSignal {
    fn drop(&mut self) {
        // SAFETY: The saved action came from sigaction for the same signal.
        unsafe { libc::sigaction(libc::SIGUSR2, &self.0, std::ptr::null_mut()) };
    }
}

fn read_with_interrupts(
    budget: Duration,
    signal_for: Duration,
    reply: Option<u8>,
    established: bool,
) -> (io::Result<usize>, u8, Duration) {
    let _serial = SIGNAL_TEST.lock().unwrap();
    // SAFETY: A zeroed action can be filled before it is passed to sigaction.
    let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
    action.sa_sigaction = interrupt_read as *const () as usize;
    action.sa_flags = 0; // Let the signal interrupt the read.
    let mut previous = std::mem::MaybeUninit::uninit();
    // SAFETY: Both pointers refer to signal actions. A successful call initializes previous.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, &action, previous.as_mut_ptr()),
            0
        );
    }
    // SAFETY: sigaction succeeded and initialized the old action.
    let _restore = RestoreSignal(unsafe { previous.assume_init() });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let mut stream = WsTcpStream::new(listener.accept().unwrap().0);
    if established {
        configure_established_ws_stream(&mut stream).unwrap();
    }

    // SAFETY: pthread_self identifies the current thread without arguments.
    let reader = unsafe { libc::pthread_self() } as usize;
    let (finished, done) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let stop_signalling = Instant::now() + signal_for;
            while Instant::now() < stop_signalling {
                // Keep data off the wire across many interrupts. The reader
                // stays in scope until this thread stops sending signals.
                if done.recv_timeout(Duration::from_millis(5))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    return;
                }
                // SAFETY: The target thread stays alive until the scope joins.
                assert_eq!(
                    unsafe { libc::pthread_kill(reader as libc::pthread_t, libc::SIGUSR2) },
                    0
                );
            }
            if let Some(byte) = reply {
                peer.write_all(&[byte]).unwrap();
            }
            let _ = done.recv_timeout(budget);
        });

        let started = Instant::now();
        stream.read_deadline = Some(started + budget);
        let mut byte = [0];
        let result = stream.read(&mut byte);
        let elapsed = started.elapsed();
        let _ = finished.send(());
        (result, byte[0], elapsed)
    })
}

#[test]
fn handshake_socket_read_retries_interrupted_read() {
    let budget = Duration::from_secs(2);
    let signal_for = Duration::from_millis(150);
    let (result, byte, _) = read_with_interrupts(budget, signal_for, Some(42), false);
    assert!(
        matches!(result, Ok(1)),
        "handshake read did not survive EINTR: {result:?}"
    );
    assert_eq!(byte, 42);

    let (result, _, _) = read_with_interrupts(budget, signal_for, Some(42), true);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
}

#[test]
fn handshake_interrupts_do_not_extend_read_deadline() {
    let budget = Duration::from_millis(250);
    let (result, _, elapsed) = read_with_interrupts(budget, Duration::from_secs(2), None, false);
    assert!(
        matches!(&result, Err(error) if error.kind() == io::ErrorKind::TimedOut),
        "expected handshake timeout, got {result:?}"
    );
    assert!(
        elapsed >= budget && elapsed < budget + Duration::from_millis(500),
        "read spent {elapsed:?} with a {budget:?} deadline"
    );
}

#[test]
fn handshake_retries_early_socket_timeout_until_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let mut stream = WsTcpStream::new(listener.accept().unwrap().0);
    let budget = Duration::from_millis(250);
    let started = Instant::now();
    let deadline = started + budget;
    let mut saw_early_timeout = false;

    let result = stream.with_deadline(Some(deadline), "read", |stream, timeout| {
        stream
            .set_read_timeout(timeout.map(|remaining| remaining.min(Duration::from_millis(10))))?;
        let result = stream.stream.read(&mut [0]);
        saw_early_timeout |= result.as_ref().is_err_and(|error| {
            error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline
        });
        result
    });
    let elapsed = started.elapsed();

    assert!(saw_early_timeout, "socket did not time out early");
    assert!(
        matches!(&result, Err(error) if error.kind() == io::ErrorKind::TimedOut),
        "expected handshake deadline after early socket timeout, got {result:?}"
    );
    assert!(
        elapsed >= budget && elapsed < budget + Duration::from_millis(500),
        "read spent {elapsed:?} with a {budget:?} deadline"
    );
}
