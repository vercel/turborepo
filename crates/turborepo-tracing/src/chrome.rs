use std::{
    cell::Cell,
    fs::File,
    io::{self, BufWriter, Write},
    marker::PhantomData,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    span,
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

thread_local! {
    static THREAD_TID: Cell<Option<u64>> = const { Cell::new(None) };
}

static NEXT_TID: AtomicU64 = AtomicU64::new(0);

fn current_tid() -> u64 {
    THREAD_TID.with(|cell| {
        if let Some(tid) = cell.get() {
            tid
        } else {
            let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
            cell.set(Some(tid));
            tid
        }
    })
}

pub(crate) struct ChromeLayer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    state: Arc<Mutex<ChromeState>>,
    include_args: bool,
    _marker: PhantomData<S>,
}

pub(crate) struct ChromeGuard {
    state: Arc<Mutex<ChromeState>>,
}

struct ChromeState {
    out: BufWriter<File>,
    started: bool,
    start: Instant,
    seen_threads: Vec<u64>,
    closed: bool,
}

struct ArgsWrapper {
    fields: Vec<(String, String)>,
}

impl<S> ChromeLayer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    pub(crate) fn new(file: File, include_args: bool) -> io::Result<(Self, ChromeGuard)> {
        let state = Arc::new(Mutex::new(ChromeState::new(file)?));
        let layer = Self {
            state: Arc::clone(&state),
            include_args,
            _marker: PhantomData,
        };
        let guard = ChromeGuard { state };
        Ok((layer, guard))
    }

    fn write(&self, write: impl FnOnce(&mut ChromeState) -> io::Result<()>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = write(&mut state);
    }
}

impl ChromeGuard {
    fn flush(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = state.finish();
    }
}

impl Drop for ChromeGuard {
    fn drop(&mut self) {
        self.flush();
    }
}

impl ChromeState {
    fn new(file: File) -> io::Result<Self> {
        let mut out = BufWriter::new(file);
        out.write_all(b"[\n")?;
        Ok(Self {
            out,
            started: false,
            start: Instant::now(),
            seen_threads: Vec::new(),
            closed: false,
        })
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.out.write_all(b"\n]")?;
        self.out.flush()
    }

    fn entry_start(&mut self) -> io::Result<()> {
        if self.started {
            self.out.write_all(b",\n")?;
        } else {
            self.started = true;
        }
        Ok(())
    }

    fn ensure_thread(&mut self, tid: u64) -> io::Result<()> {
        if self.seen_threads.contains(&tid) {
            return Ok(());
        }
        self.seen_threads.push(tid);
        let name = std::thread::current()
            .name()
            .map(str::to_owned)
            .unwrap_or_else(|| tid.to_string());
        self.entry_start()?;
        write!(
            self.out,
            "{{\"ph\":\"M\",\"pid\":1,\"name\":\"thread_name\",\"tid\":{tid},\"args\":{{\"name\":"
        )?;
        write_json_string(&mut self.out, &name)?;
        self.out.write_all(b"}}")
    }

    fn ts(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    fn write_span(
        &mut self,
        ph: &str,
        tid: u64,
        id: u64,
        metadata: &'static Metadata<'static>,
        fields: Option<&[(String, String)]>,
    ) -> io::Result<()> {
        self.ensure_thread(tid)?;
        self.entry_start()?;
        let ts = self.ts();
        write!(
            self.out,
            "{{\"ph\":\"{ph}\",\"pid\":1,\"ts\":{ts},\"name\":"
        )?;
        write_json_string(&mut self.out, metadata.name())?;
        self.out.write_all(b",\"cat\":")?;
        write_json_string(&mut self.out, metadata.target())?;
        write!(self.out, ",\"tid\":{tid},\"id\":{id}")?;
        self.write_location_and_args(metadata, fields)?;
        self.out.write_all(b"}")
    }

    fn write_event(
        &mut self,
        tid: u64,
        metadata: &'static Metadata<'static>,
        fields: Option<&[(String, String)]>,
    ) -> io::Result<()> {
        self.ensure_thread(tid)?;
        self.entry_start()?;
        let ts = self.ts();
        write!(self.out, "{{\"ph\":\"i\",\"pid\":1,\"ts\":{ts},\"name\":")?;
        write_json_string(&mut self.out, metadata.name())?;
        self.out.write_all(b",\"cat\":")?;
        write_json_string(&mut self.out, metadata.target())?;
        write!(self.out, ",\"tid\":{tid},\"s\":\"t\"")?;
        self.write_location_and_args(metadata, fields)?;
        self.out.write_all(b"}")
    }

    fn write_location_and_args(
        &mut self,
        metadata: &'static Metadata<'static>,
        fields: Option<&[(String, String)]>,
    ) -> io::Result<()> {
        if let (Some(file), Some(line)) = (metadata.file(), metadata.line()) {
            self.out.write_all(b",\".file\":")?;
            write_json_string(&mut self.out, file)?;
            write!(self.out, ",\".line\":{line}")?;
        }
        let Some(fields) = fields else {
            return Ok(());
        };
        if fields.is_empty() {
            return Ok(());
        }
        self.out.write_all(b",\"args\":{")?;
        for (i, (key, value)) in fields.iter().enumerate() {
            if i > 0 {
                self.out.write_all(b",")?;
            }
            write_json_string(&mut self.out, key)?;
            self.out.write_all(b":")?;
            write_json_string(&mut self.out, value)?;
        }
        self.out.write_all(b"}")
    }
}

impl Drop for ChromeState {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl<S> Layer<S> for ChromeLayer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        if self.include_args {
            let mut fields = Vec::new();
            attrs.record(&mut FieldVisitor {
                fields: &mut fields,
            });
            span.extensions_mut().insert(ArgsWrapper { fields });
        }
        let metadata = span.metadata();
        let root_id = root_span_id(&span);
        let extensions = span.extensions();
        let fields = args_from_extensions(&extensions);
        self.write(|state| state.write_span("b", current_tid(), root_id, metadata, fields));
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        if !self.include_args {
            return;
        }
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut extensions = span.extensions_mut();
        if let Some(args) = extensions.get_mut::<ArgsWrapper>() {
            values.record(&mut FieldVisitor {
                fields: &mut args.fields,
            });
        }
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Vec::new();
        if self.include_args {
            event.record(&mut FieldVisitor {
                fields: &mut fields,
            });
        }
        let metadata = event.metadata();
        let fields = if self.include_args {
            Some(fields.as_slice())
        } else {
            None
        };
        self.write(|state| state.write_event(current_tid(), metadata, fields));
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let metadata = span.metadata();
        let root_id = root_span_id(&span);
        let extensions = span.extensions();
        let fields = args_from_extensions(&extensions);
        self.write(|state| state.write_span("e", current_tid(), root_id, metadata, fields));
    }
}

fn root_span_id<S>(span: &tracing_subscriber::registry::SpanRef<'_, S>) -> u64
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    span.scope()
        .from_root()
        .next()
        .map(|root| root.id().into_u64())
        .unwrap_or_else(|| span.id().into_u64())
}

fn args_from_extensions<'a>(
    extensions: &'a tracing_subscriber::registry::Extensions<'_>,
) -> Option<&'a [(String, String)]> {
    extensions
        .get::<ArgsWrapper>()
        .map(|args| args.fields.as_slice())
}

struct FieldVisitor<'a> {
    fields: &'a mut Vec<(String, String)>,
}

impl Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let name = field.name();
        let value = format!("{value:?}");
        if let Some(entry) = self.fields.iter_mut().find(|(key, _)| key == name) {
            entry.1 = value;
        } else {
            self.fields.push((name.to_owned(), value));
        }
    }
}

fn write_json_string(writer: &mut impl Write, value: &str) -> io::Result<()> {
    writer.write_all(b"\"")?;
    for &byte in value.as_bytes() {
        match byte {
            b'"' => writer.write_all(b"\\\"")?,
            b'\\' => writer.write_all(b"\\\\")?,
            b'\n' => writer.write_all(b"\\n")?,
            b'\r' => writer.write_all(b"\\r")?,
            b'\t' => writer.write_all(b"\\t")?,
            0x08 => writer.write_all(b"\\b")?,
            0x0c => writer.write_all(b"\\f")?,
            0x00..=0x1f => write!(writer, "\\u{byte:04x}")?,
            _ => writer.write_all(&[byte])?,
        }
    }
    writer.write_all(b"\"")
}
