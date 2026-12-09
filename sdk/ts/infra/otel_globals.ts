import {
  propagation,
  ProxyTracerProvider,
  trace,
  type Context,
  type TextMapGetter,
  type TextMapPropagator,
  type TextMapSetter,
} from '@opentelemetry/api';
import {installContextManager, W3CPropagator} from './internal/otel/index';
import {Propagator as FieldsPropagator} from './internal/reqfields';
import {TESTING} from './internal/runtime/mod';
import {tracerProvider} from './otel';

/**
 * Encore's propagator: W3C Trace Context both ways, and the Request Context
 * fields a request carries on extraction. It injects no fields: they are
 * sent only to the app's own services, by their clients.
 */
class EncorePropagator implements TextMapPropagator {
  private readonly w3c = new W3CPropagator();
  private readonly requestContext = new FieldsPropagator();

  inject(ctx: Context, carrier: unknown, setter: TextMapSetter): void {
    this.w3c.inject(ctx, carrier, setter);
  }

  extract(ctx: Context, carrier: unknown, getter: TextMapGetter): Context {
    return this.requestContext.extract(
      this.w3c.extract(ctx, carrier, getter),
      carrier,
      getter,
    );
  }

  fields(): string[] {
    return this.w3c.fields();
  }
}

let registered = false;

/**
 * Registers Encore's tracer provider, propagator and context manager as the
 * OpenTelemetry API's globals, once, each only where the app has registered
 * none of its own: instrumentation that reads the globals then records
 * through Encore, and an app with its own OpenTelemetry setup keeps it.
 *
 * Not under tests, where Encore records no spans and a registration cannot
 * be undone.
 */
export function registerOTelGlobals(): void {
  if (registered || TESTING) return;
  registered = true;

  // The API's proxy, delegating to nothing, until a provider is registered.
  const current = trace.getTracerProvider();
  const unset = new ProxyTracerProvider().getDelegate();
  if (
    current instanceof ProxyTracerProvider &&
    current.getDelegate() === unset
  ) {
    trace.setGlobalTracerProvider(tracerProvider());
  }
  // The API's no-op propagator has no fields. Nor has an app's own that
  // injects nothing, which is kept all the same: the API takes one
  // registration and refuses this one.
  if (propagation.fields().length === 0) {
    propagation.setGlobalPropagator(new EncorePropagator());
  }
  installContextManager();
}
