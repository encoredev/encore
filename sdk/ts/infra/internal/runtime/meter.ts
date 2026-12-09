import type {Meter} from '@opentelemetry/api';
import {MeterProvider} from '../otel/meter';
import {RT, Runtime, runtimeConfig} from './mod';
import {SDK_SCOPE} from '../otel/scope';

let provider: MeterProvider | undefined;
let cached: Meter | undefined;

/** Encore's meter provider, over the runtime. Encore metrics record
 * through it; pass it to an instrumentation, or register it with
 * `metrics.setGlobalMeterProvider`. */
export function meterProvider(): MeterProvider {
  provider ??= new MeterProvider(RT.meters());
  return provider;
}

/** The meter Encore metrics are instruments of: `encore.sdk`, of the runtime's
 * version, from Encore's meter provider. */
export function meter(): Meter {
  cached ??= meterProvider().getMeter(SDK_SCOPE, Runtime.version());
  return cached;
}

/** The service this process hosts; undefined for none. */
export function hostedService(): string | undefined {
  return runtimeConfig().currentService;
}
