import type {
  Tracer as ApiTracer,
  TracerProvider as ApiTracerProvider,
} from '@opentelemetry/api';
import type {Backend} from './backend';
import {Tracer} from './tracer';

/** One tracer per instrumentation scope. */
export class TracerProvider implements ApiTracerProvider {
  private readonly tracers = new Map<string, Tracer>();

  /** @internal */
  constructor(private readonly backend: Backend) {}

  /** The tracer of the instrumentation scope `name` (at `version`), the same
   * one each time it is asked for. */
  getTracer(name: string, version?: string): ApiTracer {
    const key = `${name}\0${version ?? ''}`;
    let tracer = this.tracers.get(key);
    if (!tracer) {
      tracer = new Tracer(this.backend, {name, version});
      this.tracers.set(key, tracer);
    }
    return tracer;
  }
}
