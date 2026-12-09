import {TracerProvider} from './internal/otel/index';
import {meterProvider} from './internal/runtime/meter';
import {RT} from './internal/runtime/mod';

export {meterProvider};
export type {MeterProvider} from './internal/otel/meter';
export type {TracerProvider};

let tracers: TracerProvider | undefined;

/**
 * Returns Encore's OpenTelemetry `TracerProvider`, which records spans into the
 * runtime's telemetry pipeline. Encore records its own spans automatically,
 * and `run` and `start` register this provider as OpenTelemetry's global one
 * when the app has registered none. An app with a global provider of its own
 * passes this one to third-party instrumentations.
 */
export function tracerProvider(): TracerProvider {
  tracers ??= new TracerProvider(RT.telemetry());
  return tracers;
}
