//! tracing-subscriber initialization with privacy sanitizer layer.

use std::{
    io::{self, Write},
    sync::Once,
};

use tracing_subscriber::{fmt::MakeWriter, prelude::*};

use xingyi_privacy::sanitize;

static INIT: Once = Once::new();

#[derive(Clone, Copy, Default)]
struct SanitizingMakeWriter;

struct SanitizingWriter {
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for SanitizingMakeWriter {
    type Writer = SanitizingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SanitizingWriter { buf: Vec::new() }
    }
}

impl Write for SanitizingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let raw = String::from_utf8_lossy(&self.buf);
            let sanitized = sanitize(&raw);
            io::stderr().write_all(sanitized.as_bytes())?;
            self.buf.clear();
        }
        io::stderr().flush()
    }
}

impl Drop for SanitizingWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

pub fn init() {
    INIT.call_once(|| {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let subscriber = tracing_subscriber::registry().with(filter).with(
            tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_writer(SanitizingMakeWriter),
        );
        let _ = subscriber.try_init();
    });
}
