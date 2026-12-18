//! Platforms without named pipes: everything compiles, nothing connects. A CLI reads
//! [`Error::Unsupported`] as "no daemon" and works locally.

use super::{Error, Identity, conn::Stream};
use std::{
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub(crate) struct Signal(AtomicBool);

impl Signal {
    pub fn new() -> io::Result<Self> {
        Ok(Self(AtomicBool::new(false)))
    }
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Never constructed.
pub(crate) enum Pipe {}

impl Read for Pipe {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        match *self {}
    }
}

impl Write for Pipe {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        match *self {}
    }
    fn flush(&mut self) -> io::Result<()> {
        match *self {}
    }
}

impl Stream for Pipe {
    fn set_deadline(&mut self, _: Option<Instant>) {
        match *self {}
    }
}

/// Never constructed.
pub(crate) enum Listener {}

impl Listener {
    pub fn bind(_name: &str, _own: &Identity, _instances: u32) -> Result<Listener, Error> {
        Err(Error::Unsupported)
    }
    pub fn accept(
        &mut self,
        _shutdown: &Arc<Signal>,
        _report: &mut dyn FnMut(&io::Error),
    ) -> Result<Option<Pipe>, Error> {
        match *self {}
    }
}

pub(crate) fn own_identity() -> Result<Identity, Error> {
    Err(Error::Unsupported)
}

pub(crate) fn client_identity(pipe: &Pipe) -> Result<(u32, Identity), (u32, io::Error)> {
    match *pipe {}
}

pub(crate) fn pipe_identity(pipe: &Pipe) -> io::Result<String> {
    match *pipe {}
}

pub(crate) fn connect(
    _name: &str,
    _deadline: Option<Instant>,
) -> Result<(Pipe, u32, Identity), Error> {
    Err(Error::Unsupported)
}

pub(crate) fn keep_std_handles() {}
