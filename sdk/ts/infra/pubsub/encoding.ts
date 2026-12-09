import {testMode} from '../internal/testing/scope';

/** In test mode, the payloads {@link encodePayload} made of bytes rather than
 * JSON: a test reads them back as it published them. */
export const rawPayloads = new WeakSet<Buffer>();

/** Serialize JSON values, or preserve raw byte payloads. */
export function encodePayload(value: unknown): Buffer {
  if (value instanceof Uint8Array) {
    const data = Buffer.from(value);
    if (testMode) rawPayloads.add(data);
    return data;
  }
  const json = JSON.stringify(value);
  if (json === undefined)
    throw new TypeError('Pub/Sub payload must be JSON or bytes');
  return Buffer.from(json);
}

/**
 * The message attribute each published message carries its payload's format
 * in: `"application/json"`, or `"application/octet-stream"` for a `Buffer` or
 * `Uint8Array` payload. It tells a subscriber that reads `rawData` how to
 * read the bytes. A publisher that sets it in `attributes` keeps its own
 * value, to name the format of a bytes payload, say.
 */
export const ContentTypeAttribute = 'encore_content_type';

/** The content type {@link encodePayload} encodes `value` as. */
export function payloadContentType(value: unknown): string {
  return value instanceof Uint8Array
    ? 'application/octet-stream'
    : 'application/json';
}
