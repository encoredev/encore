import {describe, expect, test} from 'bun:test';
import {parsePath, Router} from './router';

describe('Router', () => {
  const r = new Router<string>();
  r.add(['GET'], '/users/{id}', 'get');
  r.add(['POST', 'PUT'], '/users/{id}', 'update');
  r.add(['GET'], '/users/me', 'me');
  r.add(['GET'], '/users/{id}/posts/{post}', 'post');
  r.add(['GET'], '/', 'root');

  test('matches by method and path, a literal before a parameter', () => {
    expect(r.match('GET', '/users/7')).toEqual({
      route: 'get',
      params: {id: '7'},
    });
    expect(r.match('PUT', '/users/7')?.route).toBe('update');
    expect(r.match('GET', '/users/me')).toEqual({route: 'me', params: {}});
    expect(r.match('GET', '/users/%6de')).toEqual({route: 'me', params: {}});
    expect(r.match('GET', '/users/a%20b/posts/9')).toEqual({
      route: 'post',
      params: {id: 'a b', post: '9'},
    });
    expect(r.match('GET', '/')?.route).toBe('root');
  });

  test('matches percent-encoded reserved and UTF-8 literals before parameters', () => {
    const r = new Router<string>();
    r.add(['POST'], '/v1/items:batchGet', 'batch');
    r.add(['POST'], '/v1/{id}', 'item');
    r.add(['GET'], '/café/{id}', 'cafe');
    expect(r.match('POST', '/v1/items%3AbatchGet')).toEqual({
      route: 'batch',
      params: {},
    });
    expect(r.match('POST', '/v1/a%3Ab')).toEqual({
      route: 'item',
      params: {id: 'a:b'},
    });
    expect(r.match('GET', '/caf%C3%A9/1')).toEqual({
      route: 'cafe',
      params: {id: '1'},
    });
  });

  test('HEAD takes a GET route', () => {
    expect(r.match('HEAD', '/users/7')?.route).toBe('get');
  });

  test('says which methods a path takes', () => {
    expect(r.match('DELETE', '/users/7')).toEqual({
      allowed: ['GET', 'POST', 'PUT'],
    });
  });

  test('matches no other path', () => {
    for (const path of [
      '/users',
      '/users/',
      '/users/7/',
      '/nope',
      '',
      '/users/%zz',
    ]) {
      expect([path, r.match('GET', path)]).toEqual([path, undefined]);
    }
  });

  test('matches a root wildcard at the root, its remainder empty', () => {
    const r = new Router<string>();
    r.add(['GET'], '/{*path}', 'site');
    expect(r.match('GET', '/')).toEqual({route: 'site', params: {path: ''}});
    expect(r.match('HEAD', '/')?.route).toBe('site');
    expect(r.match('GET', '/a/b')).toEqual({
      route: 'site',
      params: {path: 'a/b'},
    });
    expect(r.match('POST', '/')).toEqual({allowed: ['GET']});
  });

  test('takes a route at the root before a root wildcard, by method', () => {
    const r = new Router<string>();
    r.add(['GET', 'POST', 'DELETE'], '/{*path}', 'rest');
    r.add(['GET'], '/', 'home');
    r.add(['PUT'], '/', 'replace');
    expect(r.match('GET', '/')).toEqual({route: 'home', params: {}});
    expect(r.match('HEAD', '/')?.route).toBe('home');
    expect(r.match('PUT', '/')?.route).toBe('replace');
    expect(r.match('POST', '/')).toEqual({route: 'rest', params: {path: ''}});
    expect(r.match('PATCH', '/')).toEqual({
      allowed: ['DELETE', 'GET', 'POST', 'PUT'],
    });
  });

  test('does not match a wildcard below the root at the root', () => {
    const r = new Router<string>();
    r.add(['GET'], '/files/{*path}', 'file');
    expect(r.match('GET', '/')).toBeUndefined();
    expect(r.match('GET', '/files')).toBeUndefined();
    expect(r.match('GET', '/files/')).toEqual({
      route: 'file',
      params: {path: ''},
    });
  });

  test('refuses a route routed twice, whatever its parameters are named', () => {
    expect(() => r.add(['GET'], '/users/{id}', 'again')).toThrow(
      'duplicate route GET /users/{id}',
    );
    expect(() => r.add(['GET'], '/users/{name}', 'again')).toThrow(
      'duplicate route GET /users/{name} (conflicts with GET /users/{id})',
    );
  });

  test('names a parameter as the route it matched does', () => {
    const r = new Router<string>();
    r.add(['GET'], '/wines/{id}/details', 'details');
    r.add(['POST'], '/wines/{from}/merge', 'merge');
    r.add(['DELETE'], '/wines/{wine}', 'delete');
    r.add(['GET'], '/files/{*path}', 'file');
    r.add(['PUT'], '/files/{*rest}', 'upload');
    expect(r.match('GET', '/wines/7/details')).toEqual({
      route: 'details',
      params: {id: '7'},
    });
    expect(r.match('POST', '/wines/7/merge')).toEqual({
      route: 'merge',
      params: {from: '7'},
    });
    expect(r.match('DELETE', '/wines/7')).toEqual({
      route: 'delete',
      params: {wine: '7'},
    });
    expect(r.match('GET', '/files/a/b')).toEqual({
      route: 'file',
      params: {path: 'a/b'},
    });
    expect(r.match('PUT', '/files/a/b')).toEqual({
      route: 'upload',
      params: {rest: 'a/b'},
    });
  });
});

describe('parsePath', () => {
  test('parses literals and parameters', () => {
    expect(parsePath('/a/{b}')).toEqual([{literal: 'a'}, {param: 'b'}]);
    expect(parsePath('/')).toEqual([]);
  });

  test('refuses what is no path', () => {
    expect(() => parsePath('a')).toThrow('must start with "/"');
    expect(() => parsePath('/:id')).toThrow('expected a literal or {param}');
    expect(() => parsePath('/{a}/{a}')).toThrow(
      'defines parameter {a} more than once',
    );
    expect(() => parsePath('/x{a}')).toThrow('invalid segment');
  });
});
