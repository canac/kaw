// Strips trailing carriage returns, like trimming ['\r', '\n'] from the end of each line
const trimLine = (text, start, end) => {
  while (end > start && text.charCodeAt(end - 1) === 13) {
    end -= 1;
  }
  return text.slice(start, end);
};

const lines = function* () {
  let rest = '';
  while (true) {
    flushPending();
    const chunk = Deno.core.ops.op_stdin_chunk();
    if (chunk === null) {
      break;
    }
    const text = rest === '' ? chunk : rest + chunk;
    let start = 0;
    let end;
    while ((end = text.indexOf('\n', start)) !== -1) {
      yield trimLine(text, start, end);
      start = end + 1;
    }
    rest = text.slice(start);
  }
  if (rest !== '') {
    yield trimLine(rest, 0, rest.length);
  }
};

let args = null;
Object.defineProperty(globalThis, 'args', {
  get() {
    // Call op_args only once and cache the result
    args ||= Deno.core.ops.op_args();
    return args;
  }
});

globalThis.stdin = globalThis.s = lines();

const FLUSH_AT = 64 * 1024;
let pending = '';
let lineBuffered = null;

const flushPending = () => {
  if (pending !== '') {
    Deno.core.ops.op_write_text(pending);
    pending = '';
  }
};

const writeLine = (value) => {
  if (value !== null && value !== undefined) {
    pending += `${value}\n`;
    lineBuffered ??= Deno.core.ops.op_line_buffered();
    if (lineBuffered || pending.length >= FLUSH_AT) {
      flushPending();
    }
  }
};

const isIterable = (result) => {
  if (result === null || typeof result !== 'object' || result instanceof String) {
    // Don't iterate strings
    return false;
  }
  const method = result[Symbol.iterator];
  if (typeof method === 'function') {
    return true;
  }
  if (method === null || method === undefined) {
    return false;
  }
  throw new TypeError(`${Deno.core.ops.op_detail_string(result)} is not iterable`);
};

Object.defineProperty(globalThis, '__kawWrite', {
  value: (result) => {
    try {
      // Fast path for arrays because index iteration is faster than for-of loop
      if (Array.isArray(result)) {
        for (let index = 0; index < result.length; ++index) {
          writeLine(result[index]);
        }
      } else if (isIterable(result)) {
        for (const value of result) {
          writeLine(value);
        }
      } else {
        writeLine(result);
      }
    } finally {
      flushPending();
    }
  }
});
