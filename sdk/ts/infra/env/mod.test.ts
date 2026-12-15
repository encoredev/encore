import {describe, expect, mock, test} from 'bun:test';
import type {RuntimeConfig} from '../internal/runtime/mod';

const config: RuntimeConfig = {services: {}};
const components = {
  frontends: {
    'web-app': {
      name: 'web-app',
      url: 'https://example.com/',
      origins: ['https://example.com/', 'https://*.example.com'],
    },
  },
  gateways: {
    api: {
      name: 'api',
      url: 'https://api.example.com',
      origins: ['https://api.example.com', '*'],
    },
    internal: {name: 'internal', url: '', origins: []},
  },
};

mock.module('../internal/runtime/mod', () => ({
  runtimeConfig: () => config,
  RT: {components: () => components},
  Runtime: {},
}));

const env = await import('./mod');

describe('service', () => {
  test('its url has no trailing slash, so a path goes after it', () => {
    config.services = {users: 'http://127.0.0.1:4000/users'};
    expect(env.service('users')).toEqual({
      name: 'users',
      url: 'http://127.0.0.1:4000/users',
    });
    expect(`${env.service('users').url}/1`).toBe(
      'http://127.0.0.1:4000/users/1',
    );
  });

  test('drops a trailing slash the runtime config has', () => {
    config.services = {users: 'http://127.0.0.1:4000/users/'};
    expect(env.service('users').url).toBe('http://127.0.0.1:4000/users');
    config.services = {users: 'http://127.0.0.1:4000/'};
    expect(env.service('users').url).toBe('http://127.0.0.1:4000');
  });

  test('services sharing a base get independent metadata', () => {
    const base = 'https://example.com/shared/';
    config.services = {users: base, orders: base};
    env.service('users').url = 'https://other.example.com';
    expect(env.service('users').url).toBe('https://example.com/shared');
    expect(env.service('orders')).toEqual({
      name: 'orders',
      url: 'https://example.com/shared',
    });
  });

  test('throws for an unknown service', () => {
    config.services = {};
    expect(() => env.service('nope')).toThrow('unknown service');
  });
});

describe('frontend', () => {
  test('its url is the first origin, without a trailing slash', () => {
    expect(env.frontend('web-app')).toEqual({
      name: 'web-app',
      url: 'https://example.com',
      origins: ['https://example.com/', 'https://*.example.com'],
    });
  });

  test('is the same object every call', () => {
    expect(env.frontend('web-app')).toBe(env.frontend('web-app'));
  });

  test('throws for a name the app has not, spelled one way', () => {
    expect(() => env.frontend('web_app')).toThrow(
      'no URL is known for frontend "web_app"',
    );
    expect(() => env.frontend('nope')).toThrow(
      'no URL is known for frontend "nope"',
    );
  });
});

describe('gateway', () => {
  test('its url is the first origin', () => {
    expect(env.gateway('api')).toEqual({
      name: 'api',
      url: 'https://api.example.com',
      origins: ['https://api.example.com', '*'],
    });
  });

  test('throws for a gateway with no origins, or of no name', () => {
    expect(() => env.gateway('internal')).toThrow(
      'no origins are configured for it in this environment',
    );
    expect(() => env.gateway('a_pi')).toThrow(
      'no gateway with that name exists in this app',
    );
  });
});
