// Adaptado de `alacritty_terminal::event_loop` (alacritty_terminal 0.26.0,
// Copyright 2020 The Alacritty Project, Apache License 2.0).
// Cambios de los colaboradores de Mergeon (también Apache-2.0): sin grabación
// de ref-tests, hilo con nombre de `std`, y un `tap` que recibe cada bloque de
// bytes y lo pasa al parser (para las OSC que alacritty no atiende y las
// marcas de prompt, que necesitan el cursor a mitad de bloque).

//! Hilo de E/S de la PTY: lee la salida del proceso, la pasa por el parser de
//! alacritty con el `Term` bloqueado, y escribe en la PTY lo que llega por el
//! canal (teclado, pegado, respuestas a consultas del terminal).

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, OnResize, WindowSize};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::tty::{self, EventedPty, EventedReadWrite};
use alacritty_terminal::vte::ansi;
use log::error;
use polling::{Event as PollingEvent, Events, PollMode, Poller};

// Las claves con que `alacritty_terminal::tty` registra la PTY en el poller.
// En Unix son `pub(crate)`; los valores se comprueban en un test.
#[cfg(unix)]
const PTY_READ_WRITE_TOKEN: usize = 0;
#[cfg(unix)]
const PTY_CHILD_EVENT_TOKEN: usize = 1;
#[cfg(windows)]
use alacritty_terminal::tty::{PTY_CHILD_EVENT_TOKEN, PTY_READ_WRITE_TOKEN};

/// Bytes leídos antes de forzar la sincronización con el terminal.
const READ_BUFFER_SIZE: usize = 0x10_0000;
/// Bytes leídos como máximo con el terminal bloqueado.
const MAX_LOCKED_READ: usize = u16::MAX as usize;

#[derive(Debug)]
pub enum Msg {
    Input(Cow<'static, [u8]>),
    Resize(WindowSize),
    Shutdown,
}

#[derive(Clone)]
pub struct LoopSender {
    sender: Sender<Msg>,
    poller: Arc<Poller>,
}

impl LoopSender {
    pub fn send(&self, msg: Msg) -> io::Result<()> {
        self.sender
            .send(msg)
            .map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "PTY loop closed"))?;
        self.poller.notify()
    }
}

pub struct PtyLoop<U: EventListener, F: FnMut(&[u8], &mut Term<U>, &mut ansi::Processor)> {
    poll: Arc<Poller>,
    pty: tty::Pty,
    rx: PeekableReceiver,
    tx: Sender<Msg>,
    terminal: Arc<FairMutex<Term<U>>>,
    event_proxy: U,
    tap: F,
}

impl<U, F> PtyLoop<U, F>
where
    U: EventListener + Send + 'static,
    F: FnMut(&[u8], &mut Term<U>, &mut ansi::Processor) + Send + 'static,
{
    pub fn new(
        terminal: Arc<FairMutex<Term<U>>>,
        event_proxy: U,
        pty: tty::Pty,
        tap: F,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            poll: Poller::new()?.into(),
            pty,
            tx,
            rx: PeekableReceiver::new(rx),
            terminal,
            event_proxy,
            tap,
        })
    }

    pub fn sender(&self) -> LoopSender {
        LoopSender {
            sender: self.tx.clone(),
            poller: self.poll.clone(),
        }
    }

    /// Vacía el canal. Devuelve `false` si llegó `Shutdown`.
    fn drain_recv_channel(&mut self, state: &mut State) -> bool {
        while let Some(msg) = self.rx.recv() {
            match msg {
                Msg::Input(input) => state.write_list.push_back(input),
                Msg::Resize(size) => self.pty.on_resize(size),
                Msg::Shutdown => return false,
            }
        }
        true
    }

    fn pty_read(&mut self, state: &mut State, buf: &mut [u8]) -> io::Result<()> {
        let mut unprocessed = 0;
        let mut processed = 0;

        // Reserva el siguiente bloqueo del terminal para la lectura.
        let _lease = Some(self.terminal.lease());
        let mut terminal = None;

        loop {
            match self.pty.reader().read(&mut buf[unprocessed..]) {
                // Windows/macOS: no queda nada que leer.
                Ok(0) if unprocessed == 0 => break,
                Ok(got) => unprocessed += got,
                Err(err) => match err.kind() {
                    ErrorKind::Interrupted | ErrorKind::WouldBlock => {
                        if unprocessed == 0 {
                            break;
                        }
                    }
                    _ => return Err(err),
                },
            }

            let terminal = match &mut terminal {
                Some(terminal) => terminal,
                None => terminal.insert(match self.terminal.try_lock_unfair() {
                    None if unprocessed >= READ_BUFFER_SIZE => self.terminal.lock_unfair(),
                    None => continue,
                    Some(terminal) => terminal,
                }),
            };

            // El tap pasa los bytes a alacritty (en trozos, si necesita ver
            // el cursor a mitad de bloque).
            (self.tap)(&buf[..unprocessed], &mut **terminal, &mut state.parser);

            processed += unprocessed;
            unprocessed = 0;

            if processed >= MAX_LOCKED_READ {
                break;
            }
        }

        if state.parser.sync_bytes_count() < processed && processed > 0 {
            self.event_proxy.send_event(Event::Wakeup);
        }
        Ok(())
    }

    fn pty_write(&mut self, state: &mut State) -> io::Result<()> {
        state.ensure_next();

        'write_many: while let Some(mut current) = state.writing.take() {
            loop {
                match self.pty.writer().write(current.remaining_bytes()) {
                    Ok(0) => {
                        state.writing = Some(current);
                        break 'write_many;
                    }
                    Ok(n) => {
                        current.written += n;
                        if current.finished() {
                            state.goto_next();
                            break;
                        }
                    }
                    Err(err) => {
                        state.writing = Some(current);
                        match err.kind() {
                            ErrorKind::Interrupted | ErrorKind::WouldBlock => break 'write_many,
                            _ => return Err(err),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn spawn(mut self) -> io::Result<JoinHandle<()>> {
        std::thread::Builder::new()
            .name("mergeon-pty".into())
            .spawn(move || self.run())
    }

    fn run(&mut self) {
        let mut state = State::default();
        let mut buf = vec![0u8; READ_BUFFER_SIZE];

        let poll_opts = PollMode::Level;
        let mut interest = PollingEvent::readable(0);

        // SAFETY: la PTY se desregistra al salir del bucle, antes de soltarla.
        if let Err(err) = unsafe { self.pty.register(&self.poll, interest, poll_opts) } {
            error!("PTY: no se pudo registrar en el poller: {err}");
            return;
        }

        let mut events = Events::with_capacity(NonZeroUsize::new(1024).unwrap());

        'event_loop: loop {
            let timeout = state
                .parser
                .sync_timeout()
                .sync_timeout()
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));

            events.clear();
            if let Err(err) = self.poll.wait(&mut events, timeout) {
                match err.kind() {
                    ErrorKind::Interrupted => continue,
                    _ => {
                        error!("PTY: error del poller: {err}");
                        break 'event_loop;
                    }
                }
            }

            // Venció una actualización sincronizada (DECSET 2026).
            if events.is_empty() && self.rx.peek().is_none() {
                state.parser.stop_sync(&mut *self.terminal.lock());
                self.event_proxy.send_event(Event::Wakeup);
                continue;
            }

            if !self.drain_recv_channel(&mut state) {
                break;
            }

            for event in events.iter() {
                match event.key {
                    PTY_CHILD_EVENT_TOKEN => {
                        if let Some(tty::ChildEvent::Exited(status)) = self.pty.next_child_event() {
                            // Lo que el proceso escribió justo antes de salir.
                            let _ = self.pty_read(&mut state, &mut buf);
                            if let Some(status) = status {
                                self.event_proxy.send_event(Event::ChildExit(status));
                            }
                            self.terminal.lock().exit();
                            self.event_proxy.send_event(Event::Wakeup);
                            break 'event_loop;
                        }
                    }
                    PTY_READ_WRITE_TOKEN => {
                        if event.is_interrupt() {
                            continue;
                        }
                        if event.readable
                            && let Err(err) = self.pty_read(&mut state, &mut buf)
                        {
                            // Linux: `read` del maestro da EIO cuando el
                            // esclavo cuelga; llega luego `Exited`.
                            #[cfg(target_os = "linux")]
                            if err.raw_os_error() == Some(libc_eio()) {
                                continue;
                            }
                            error!("PTY: error de lectura: {err}");
                            break 'event_loop;
                        }
                        if event.writable
                            && let Err(err) = self.pty_write(&mut state)
                        {
                            error!("PTY: error de escritura: {err}");
                            break 'event_loop;
                        }
                    }
                    _ => {}
                }
            }

            let needs_write = state.needs_write();
            if needs_write != interest.writable {
                interest.writable = needs_write;
                if let Err(err) = self.pty.reregister(&self.poll, interest, poll_opts) {
                    error!("PTY: no se pudo re-registrar: {err}");
                    break 'event_loop;
                }
            }
        }

        let _ = self.pty.deregister(&self.poll);
    }
}

#[cfg(target_os = "linux")]
const fn libc_eio() -> i32 {
    5
}

struct Writing {
    source: Cow<'static, [u8]>,
    written: usize,
}

impl Writing {
    fn remaining_bytes(&self) -> &[u8] {
        &self.source[self.written..]
    }

    fn finished(&self) -> bool {
        self.written >= self.source.len()
    }
}

#[derive(Default)]
struct State {
    write_list: VecDeque<Cow<'static, [u8]>>,
    writing: Option<Writing>,
    parser: ansi::Processor,
}

impl State {
    fn ensure_next(&mut self) {
        if self.writing.is_none() {
            self.goto_next();
        }
    }

    fn goto_next(&mut self) {
        self.writing = self
            .write_list
            .pop_front()
            .map(|source| Writing { source, written: 0 });
    }

    fn needs_write(&self) -> bool {
        self.writing.is_some() || !self.write_list.is_empty()
    }
}

struct PeekableReceiver {
    rx: Receiver<Msg>,
    peeked: Option<Msg>,
}

impl PeekableReceiver {
    fn new(rx: Receiver<Msg>) -> Self {
        Self { rx, peeked: None }
    }

    fn peek(&mut self) -> Option<&Msg> {
        if self.peeked.is_none() {
            self.peeked = self.rx.try_recv().ok();
        }
        self.peeked.as_ref()
    }

    fn recv(&mut self) -> Option<Msg> {
        if self.peeked.is_some() {
            return self.peeked.take();
        }
        match self.rx.try_recv() {
            // El `Terminal` dueño del canal ya no existe: equivale a Shutdown.
            Err(TryRecvError::Disconnected) => Some(Msg::Shutdown),
            res => res.ok(),
        }
    }
}
