import type {Backend} from './backend';
import {ATTR_LEN, HEADER_LEN, TYPE_I64, TYPE_STR} from './encode';

/** Records spans at the native pipeline boundary without a runtime. */
export function recordSpans() {
  const spans: ReturnType<typeof decode>[] = [];
  let id = 0;
  const backend: Backend = {
    startSpan(_name, _kind, parent, tracestate) {
      const ctx = Buffer.from(parent ?? Buffer.alloc(25));
      ctx.writeBigUInt64BE(BigInt(++id), 16);
      return {
        ctx,
        tracestate: tracestate ?? '',
        startUnixNanos: 1000n,
        startMonoNanos: 7n,
      };
    },
    endSpan(packed) {
      spans.push(decode(packed));
    },
  };
  return {backend, spans};
}

function decode(buf: Buffer) {
  // These spans have only string/integer attributes and no links or events.
  const table = HEADER_LEN + buf.readUInt32LE(8) * ATTR_LEN;
  const str = (ref: number) => {
    const start = table + buf.readUInt32LE(ref);
    return buf.toString('utf8', start, start + buf.readUInt32LE(ref + 4));
  };
  const attributes: Record<string, string | number> = {};
  for (let i = 0; i < buf.readUInt32LE(4); i++) {
    const off = HEADER_LEN + i * ATTR_LEN;
    switch (buf[off + 8]) {
      case TYPE_STR:
        attributes[str(off)] = str(off + 16);
        break;
      case TYPE_I64:
        attributes[str(off)] = Number(buf.readBigInt64LE(off + 16));
        break;
      default:
        throw new Error('unexpected span attribute type');
    }
  }
  return {
    name: str(24),
    scope: str(104),
    kind: buf[1],
    status: buf[2],
    traceparent: `00-${buf.toString('hex', 48, 64)}-${buf.toString('hex', 64, 72)}-${buf.toString('hex', 3, 4)}`,
    parent: buf.toString('hex', 72, 80),
    attributes,
    events: buf.readUInt32LE(16),
  };
}
