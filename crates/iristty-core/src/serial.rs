use crate::pty::TerminalDimensions;
use crate::session::{SessionTransport, TransportError};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SerialPortInfo {
    pub port_name: String,
    pub port_type: String,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SerialParity {
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SerialFlowControl {
    None,
    Software,
    Hardware,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerialConnectRequest {
    pub port_name: String,
    pub baud_rate: u32,
    pub data_bits: u8,
    pub parity: SerialParity,
    pub stop_bits: u8,
    pub flow_control: SerialFlowControl,
    pub environment: Option<String>,
}

pub fn list_available_ports() -> Result<Vec<SerialPortInfo>, TransportError> {
    let ports = serialport::available_ports()
        .map_err(|e| TransportError::Io(format!("failed to enumerate serial ports: {e}")))?;

    let mut result = Vec::with_capacity(ports.len());
    for p in ports {
        let (port_type, manufacturer, product) = match p.port_type {
            serialport::SerialPortType::UsbPort(info) => {
                ("USB".to_string(), info.manufacturer, info.product)
            }
            serialport::SerialPortType::BluetoothPort => ("Bluetooth".to_string(), None, None),
            serialport::SerialPortType::PciPort => ("PCI".to_string(), None, None),
            serialport::SerialPortType::Unknown => ("Unknown".to_string(), None, None),
        };
        result.push(SerialPortInfo {
            port_name: p.port_name,
            port_type,
            manufacturer,
            product,
        });
    }
    Ok(result)
}

fn is_transient_access_denied(err: &serialport::Error) -> bool {
    if err.kind() == serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied) {
        return true;
    }
    let msg = err.description.to_lowercase();
    msg.contains("access is denied") || msg.contains("アクセスが拒否されました")
}

pub struct SerialSessionHandle {
    host_label: String,
    environment: Option<String>,
    stopping: Arc<AtomicBool>,
    write_tx: Mutex<Option<SyncSender<Vec<u8>>>>,
    worker_ids: [std::thread::ThreadId; 2],
    workers: Mutex<SerialWorkers>,
}

struct SerialWorkers {
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    result: Option<Result<(), String>>,
}

impl SerialSessionHandle {
    /// The close callback runs on the reader worker; enqueue cleanup on another thread.
    pub fn open_and_spawn_reader<FOutput, FClosed>(
        req: SerialConnectRequest,
        on_output: FOutput,
        on_closed: FClosed,
    ) -> Result<Self, TransportError>
    where
        FOutput: FnMut(Vec<u8>) -> bool + Send + 'static,
        FClosed: FnOnce(Option<String>) + Send + 'static,
    {
        let data_bits = match req.data_bits {
            5 => serialport::DataBits::Five,
            6 => serialport::DataBits::Six,
            7 => serialport::DataBits::Seven,
            _ => serialport::DataBits::Eight,
        };
        let parity = match req.parity {
            SerialParity::None => serialport::Parity::None,
            SerialParity::Odd => serialport::Parity::Odd,
            SerialParity::Even => serialport::Parity::Even,
        };
        let stop_bits = match req.stop_bits {
            2 => serialport::StopBits::Two,
            _ => serialport::StopBits::One,
        };
        let flow_control = match req.flow_control {
            SerialFlowControl::None => serialport::FlowControl::None,
            SerialFlowControl::Software => serialport::FlowControl::Software,
            SerialFlowControl::Hardware => serialport::FlowControl::Hardware,
        };

        let builder = serialport::new(&req.port_name, req.baud_rate)
            .data_bits(data_bits)
            .parity(parity)
            .stop_bits(stop_bits)
            .flow_control(flow_control)
            .timeout(Duration::from_millis(120));

        let started_at = Instant::now();
        let mut attempt = 0_u8;
        let max_retries = 6_u8;
        let port = loop {
            match builder.clone().open() {
                Ok(p) => break p,
                Err(e) if attempt < max_retries && is_transient_access_denied(&e) => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => {
                    return Err(TransportError::Io(format!(
                        "failed to open {} after {} retries in {}ms (kind={:?}, desc={}): {e}",
                        req.port_name,
                        attempt,
                        started_at.elapsed().as_millis(),
                        e.kind(),
                        e.description
                    )));
                }
            }
        };

        let writer_port = port
            .try_clone()
            .map_err(|e| TransportError::Io(format!("failed to clone serial writer: {e}")))?;

        Ok(Self::spawn_workers(
            format!("{}@{}", req.port_name, req.baud_rate),
            req.environment,
            port,
            writer_port,
            on_output,
            on_closed,
        ))
    }

    fn spawn_workers<R, W, FOutput, FClosed>(
        host_label: String,
        environment: Option<String>,
        mut reader_port: R,
        mut writer_port: W,
        mut on_output: FOutput,
        on_closed: FClosed,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        FOutput: FnMut(Vec<u8>) -> bool + Send + 'static,
        FClosed: FnOnce(Option<String>) + Send + 'static,
    {
        let stopping = Arc::new(AtomicBool::new(false));
        let writer_stopping = Arc::clone(&stopping);
        let reader_stopping = Arc::clone(&stopping);
        let (writer_error_tx, writer_error_rx) = mpsc::channel();
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
        let writer_thread = std::thread::spawn(move || {
            while !writer_stopping.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_millis(120)) {
                    Ok(chunk) => {
                        let mut remaining = chunk.as_slice();
                        while !remaining.is_empty() {
                            if writer_stopping.load(Ordering::Acquire) {
                                return;
                            }
                            let pending = &remaining[..remaining.len().min(4096)];
                            let error = match writer_port.write(pending) {
                                Ok(0) => Some("serial write error: zero bytes written".to_string()),
                                Ok(n) => {
                                    remaining = &remaining[n..];
                                    None
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => None,
                                Err(err) => Some(format!("serial write error: {err}")),
                            };
                            if let Some(error) = error {
                                let _ = writer_error_tx.send(error);
                                writer_stopping.store(true, Ordering::Release);
                                return;
                            }
                        }
                        // COMPort::flush drains the device and can ignore write timeouts.
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut end_reason: Option<String> = None;

            while !reader_stopping.load(Ordering::Acquire) {
                match reader_port.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if !on_output(buf[..n].to_vec()) {
                            end_reason = Some("serial output channel closed".to_string());
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(e) => {
                        end_reason = Some(format!("serial read error: {e}"));
                        break;
                    }
                }
            }

            reader_stopping.store(true, Ordering::Release);
            if end_reason.is_none() {
                end_reason = writer_error_rx.try_recv().ok();
            }
            drop(reader_port);
            on_closed(end_reason);
        });

        let worker_ids = [reader_thread.thread().id(), writer_thread.thread().id()];
        Self {
            host_label,
            environment,
            stopping,
            write_tx: Mutex::new(Some(tx)),
            worker_ids,
            workers: Mutex::new(SerialWorkers {
                writer: Some(writer_thread),
                reader: Some(reader_thread),
                result: None,
            }),
        }
    }

    /// Stop accepting input and join both workers before returning, including concurrent callers.
    /// Pending input is discarded; synchronous port I/O must have a finite timeout.
    pub fn close(&self) -> Result<(), TransportError> {
        if self.worker_ids.contains(&std::thread::current().id()) {
            return Err(TransportError::Io(
                "serial workers must be joined from a separate shutdown task".to_string(),
            ));
        }
        self.stopping.store(true, Ordering::Release);
        self.write_tx
            .lock()
            .map_err(|_| TransportError::Io("serial write lock poisoned".to_string()))?
            .take();

        let mut workers = self
            .workers
            .lock()
            .map_err(|_| TransportError::Io("serial worker lock poisoned".to_string()))?;
        if let Some(result) = &workers.result {
            return result.clone().map_err(TransportError::Io);
        }
        let mut failures = Vec::new();
        for (name, worker) in [
            ("reader", workers.reader.take()),
            ("writer", workers.writer.take()),
        ] {
            if let Some(worker) = worker {
                if worker.join().is_err() {
                    failures.push(format!("serial {name} worker panicked"));
                }
            }
        }
        let result = if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        };
        workers.result = Some(result.clone());
        result.map_err(TransportError::Io)
    }
}

impl SessionTransport for SerialSessionHandle {
    fn host_label(&self) -> &str {
        &self.host_label
    }

    fn environment_tag(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    fn write_bytes(&self, data: Vec<u8>) -> Result<(), TransportError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let sender = {
            let guard = self
                .write_tx
                .lock()
                .map_err(|_| TransportError::Io("serial write lock poisoned".to_string()))?;
            guard.as_ref().cloned().ok_or(TransportError::Closed)?
        };
        sender.try_send(data).map_err(|err| match err {
            TrySendError::Full(_) => TransportError::Io("serial transmit queue full".to_string()),
            TrySendError::Disconnected(_) => TransportError::Closed,
        })
    }

    fn resize(&self, _dims: TerminalDimensions) -> Result<(), TransportError> {
        Ok(())
    }

    fn shutdown(&self) {
        if let Err(err) = self.close() {
            eprintln!("{err}");
        }
    }

    fn shutdown_and_wait(&self) -> Result<(), TransportError> {
        self.close()
    }
}

impl Drop for SerialSessionHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::AtomicUsize;

    struct IdleReader {
        dropped: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
    }

    impl Read for IdleReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(10));
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    impl Drop for IdleReader {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    struct TestWriter {
        dropped: Arc<AtomicBool>,
        fail: bool,
        received: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for TestWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                let written = bytes.len().min(3);
                self.received
                    .lock()
                    .unwrap()
                    .extend_from_slice(&bytes[..written]);
                Ok(written)
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("serial writes must not wait for a driver drain");
        }
    }

    impl Drop for TestWriter {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    #[test]
    fn idle_close_joins_both_workers_before_all_callers_return() {
        let reader_dropped = Arc::new(AtomicBool::new(false));
        let writer_dropped = Arc::new(AtomicBool::new(false));
        let received = Arc::new(Mutex::new(Vec::new()));
        let reads = Arc::new(AtomicUsize::new(0));
        let (closed_tx, closed_rx) = mpsc::channel();
        let handle = Arc::new(SerialSessionHandle::spawn_workers(
            "COM3@115200".to_string(),
            None,
            IdleReader {
                dropped: Arc::clone(&reader_dropped),
                reads: Arc::clone(&reads),
            },
            TestWriter {
                dropped: Arc::clone(&writer_dropped),
                fail: false,
                received: Arc::clone(&received),
            },
            |_| true,
            move |reason| closed_tx.send(reason).unwrap(),
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while reads.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(reads.load(Ordering::Relaxed) > 0);
        let payload = b"\0serial\xff".repeat(1500);
        handle.write_bytes(payload.clone()).unwrap();
        while received.lock().unwrap().len() < payload.len() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(*received.lock().unwrap(), payload);

        let (done_tx, done_rx) = mpsc::channel();
        let closers: Vec<_> = (0..2)
            .map(|_| {
                let handle = Arc::clone(&handle);
                let done_tx = done_tx.clone();
                let reader_dropped = Arc::clone(&reader_dropped);
                let writer_dropped = Arc::clone(&writer_dropped);
                std::thread::spawn(move || {
                    let result = handle.close();
                    done_tx
                        .send((
                            result.is_ok(),
                            reader_dropped.load(Ordering::Acquire),
                            writer_dropped.load(Ordering::Acquire),
                        ))
                        .unwrap();
                })
            })
            .collect();
        for _ in 0..2 {
            assert_eq!(
                done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                (true, true, true)
            );
        }
        for closer in closers {
            closer.join().unwrap();
        }
        assert_eq!(
            closed_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            None
        );
        assert!(matches!(
            handle.write_bytes(vec![1]),
            Err(TransportError::Closed)
        ));
    }

    #[test]
    fn writer_failure_stops_reader_and_reports_reason() {
        let (closed_tx, closed_rx) = mpsc::channel();
        let handle = SerialSessionHandle::spawn_workers(
            "COM3@9600".to_string(),
            None,
            IdleReader {
                dropped: Arc::new(AtomicBool::new(false)),
                reads: Arc::new(AtomicUsize::new(0)),
            },
            TestWriter {
                dropped: Arc::new(AtomicBool::new(false)),
                fail: true,
                received: Arc::new(Mutex::new(Vec::new())),
            },
            |_| true,
            move |reason| closed_tx.send(reason).unwrap(),
        );
        assert!(handle.write_bytes(vec![1]).is_ok());
        let reason = closed_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert!(reason.contains("serial write error"));
        assert!(handle.close().is_ok());
    }

    #[test]
    fn close_cancels_remaining_partial_writes_instead_of_draining_the_queue() {
        struct PartialWriter {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            writes: Arc<AtomicUsize>,
        }

        impl Write for PartialWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                self.writes.fetch_add(1, Ordering::Relaxed);
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("shutdown must not drain pending serial output");
            }
        }

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writes = Arc::new(AtomicUsize::new(0));
        let handle = Arc::new(SerialSessionHandle::spawn_workers(
            "COM3@9600".to_string(),
            None,
            IdleReader {
                dropped: Arc::new(AtomicBool::new(false)),
                reads: Arc::new(AtomicUsize::new(0)),
            },
            PartialWriter {
                started: started_tx,
                release: release_rx,
                writes: Arc::clone(&writes),
            },
            |_| true,
            |_| {},
        ));
        handle.write_bytes(vec![1; 8193]).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let closing_handle = Arc::clone(&handle);
        let (done_tx, done_rx) = mpsc::channel();
        let closing = std::thread::spawn(move || {
            done_tx.send(closing_handle.close().is_ok()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.stopping.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(handle.stopping.load(Ordering::Acquire));
        release_tx.send(()).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        closing.join().unwrap();
        assert_eq!(writes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn reader_callback_can_schedule_shutdown_on_another_thread() {
        let (handle_tx, handle_rx) = mpsc::channel::<Arc<SerialSessionHandle>>();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = Arc::new(SerialSessionHandle::spawn_workers(
            "COM3@115200".to_string(),
            None,
            io::empty(),
            io::sink(),
            |_| true,
            move |_| {
                let handle = handle_rx.recv().unwrap();
                assert!(handle.close().is_err());
                std::thread::spawn(move || {
                    done_tx.send(handle.close().is_ok()).unwrap();
                });
            },
        ));
        handle_tx.send(Arc::clone(&handle)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(handle.close().is_ok());
    }
}
