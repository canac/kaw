#![warn(
    clippy::pedantic,
    clippy::nursery,
    clippy::expect_used,
    clippy::unwrap_used
)]
#![allow(clippy::significant_drop_tightening)]

use deno_core::anyhow::{Error, Result};
use deno_core::v8::{self, Local};
use deno_core::{JsRuntime, RuntimeOptions, exception_to_err, extension, op2, scope};
use std::cell::{Cell, RefCell};
use std::env::args_os;
use std::io::{
    BufRead, BufReader, BufWriter, Error as IoError, ErrorKind, IsTerminal, StdinLock, StdoutLock,
    Write, stdin, stdout,
};
use std::process::exit;
use tokio::runtime::Builder;

static RUNTIME_SNAPSHOT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/KAW_SNAPSHOT.bin"));

thread_local! {
    static STDIN: RefCell<BufReader<StdinLock<'static>>> =
        RefCell::new(BufReader::with_capacity(MAX_CHUNK, stdin().lock()));
    static STDOUT: RefCell<BufWriter<StdoutLock<'static>>> =
        RefCell::new(BufWriter::new(stdout().lock()));
    static LINE_BUFFERED: Cell<bool> = const { Cell::new(false) };
}

const MIN_CHUNK: usize = 4 * 1024;
const MAX_CHUNK: usize = 64 * 1024;

thread_local! {
    // Starts small so early exits like `stdin.take(10)` don't pay for a full chunk
    static CHUNK_SIZE: Cell<usize> = const { Cell::new(MIN_CHUNK) };
    // Bytes of a UTF-8 character split across two chunks
    static CARRY: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static INVALID_INPUT: Cell<bool> = const { Cell::new(false) };
}

fn exit_read_failed(message: &str) -> ! {
    flush_stdout();
    eprintln!("Error: Failed to read stdin: {message}");
    exit(1);
}

/// Returns the next chunk of stdin, which may end mid-line, or `None` at EOF.
/// Returns early rather than block once it holds a complete line, so streaming input stays responsive.
#[op2]
#[string]
fn op_stdin_chunk() -> Option<String> {
    const INVALID_UTF8: &str = "stream did not contain valid UTF-8";
    if INVALID_INPUT.get() {
        exit_read_failed(INVALID_UTF8);
    }
    let target = CHUNK_SIZE.get();
    CHUNK_SIZE.set((target * 2).min(MAX_CHUNK));
    let mut chunk = CARRY.take();
    chunk.reserve(target);
    let mut has_newline = false;
    let mut eof = false;
    STDIN.with_borrow_mut(|reader| {
        while chunk.len() < target {
            if reader.buffer().is_empty() {
                if has_newline {
                    break;
                }
                flush_stdout();
            }
            let buf = match reader.fill_buf() {
                Ok(buf) => buf,
                Err(err) => exit_read_failed(&err.to_string()),
            };
            if buf.is_empty() {
                eof = true;
                break;
            }
            let take = buf.len().min(target - chunk.len());
            has_newline = has_newline || buf[..take].contains(&b'\n');
            chunk.extend_from_slice(&buf[..take]);
            reader.consume(take);
        }
    });
    if chunk.is_empty() {
        return None;
    }
    match String::from_utf8(chunk) {
        Ok(text) => Some(text),
        Err(err) => {
            let valid = err.utf8_error().valid_up_to();
            let incomplete = err.utf8_error().error_len().is_none() && !eof;
            let mut bytes = err.into_bytes();
            if incomplete {
                CARRY.set(bytes.split_off(valid));
            } else if valid == 0 {
                exit_read_failed(INVALID_UTF8);
            } else {
                // Return the valid lines first, then fail on the next call
                INVALID_INPUT.set(true);
                bytes.truncate(valid);
            }
            String::from_utf8(bytes).ok()
        }
    }
}

#[op2]
#[serde]
fn op_args() -> Vec<String> {
    // Skip the first (command) and second (expression) arguments and return the rest
    args_os()
        .skip(2)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn flush_stdout() {
    if let Err(err) = STDOUT.with_borrow_mut(Write::flush) {
        exit_write_failed(&err);
    }
}

fn exit_write_failed(err: &IoError) -> ! {
    if err.kind() == ErrorKind::BrokenPipe {
        exit(0);
    }
    eprintln!("Error: Failed to write stdout: {err}");
    exit(1);
}

/// Writes text that already ends in a newline
#[op2(fast)]
fn op_write_text(#[string] text: &str) {
    let written = STDOUT.with_borrow_mut(|writer| -> Result<(), IoError> {
        writer.write_all(text.as_bytes())?;
        if LINE_BUFFERED.get() {
            writer.flush()?;
        }
        Ok(())
    });
    if let Err(err) = written {
        exit_write_failed(&err);
    }
}

#[op2(fast)]
fn op_line_buffered() -> bool {
    LINE_BUFFERED.get()
}

/// Stringifies without invoking user code, matching how V8 formats values in its own messages
#[op2]
#[string]
fn op_detail_string<'s>(scope: &v8::PinScope<'s, '_>, value: Local<'s, v8::Value>) -> String {
    value
        .to_detail_string(scope)
        .map_or_else(String::new, |detail| detail.to_rust_string_lossy(scope))
}

extension!(
    kaw,
    ops = [
        op_stdin_chunk,
        op_args,
        op_write_text,
        op_line_buffered,
        op_detail_string
    ]
);

fn execute_expression(expression: String) -> Result<()> {
    let mut js_runtime = JsRuntime::new(RuntimeOptions {
        extensions: vec![kaw::init()],
        startup_snapshot: Some(RUNTIME_SNAPSHOT),
        ..Default::default()
    });
    let result = js_runtime.execute_script("kaw:expression.js", expression)?;

    scope!(scope, js_runtime);
    let result = Local::new(scope, result);
    let global = scope.get_current_context().global(scope);
    let write = v8::String::new(scope, "__kawWrite")
        .and_then(|key| global.get(scope, key.into()))
        .and_then(|write| write.try_cast::<v8::Function>().ok())
        .ok_or_else(|| Error::msg("__kawWrite is missing from the runtime"))?;

    v8::tc_scope!(tc, scope);
    let receiver = v8::undefined(tc).into();
    let written = write
        .call(tc, receiver, &[result])
        .map(drop)
        .ok_or_else(|| {
            // Only a terminated isolate fails without an exception
            let exception = tc.exception().unwrap_or_else(|| v8::undefined(tc).into());
            exception_to_err(tc, exception, false, true).into()
        });

    flush_stdout();
    written
}

fn main() -> Result<()> {
    // Skip the first argument (program) and consume the next argument to get the expression
    let Some(expression) = args_os().nth(1) else {
        eprintln!("Usage: kaw [expression] [args...]");
        exit(2);
    };

    let runtime = Builder::new_current_thread().enable_all().build()?;
    let _guard = runtime.enter();
    let expression = expression.to_string_lossy().into_owned();
    // Optimize for latency instead of throughput when there is a terminal
    LINE_BUFFERED.set(stdout().is_terminal());
    execute_expression(expression)
}
