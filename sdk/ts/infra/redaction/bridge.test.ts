import {expect, test} from 'bun:test';

// Isolate the runtime mock from native integration tests.
test('flat exchanges preserve the bridge contract and return copies', () => {
  const child = Bun.spawnSync({
    cmd: [
      process.execPath,
      '-e',
      `
      import {mock, expect} from 'bun:test';
      import {create, createFileRegistry} from '@bufbuild/protobuf';
      import {FileDescriptorSetSchema} from '@bufbuild/protobuf/wkt';
      const calls = [];
      const bytes = Buffer.from([0, 255]);
      const pair = [['x-secret', 'café']];
      const encoded = pair;
      let withheld = false;
      let url = {route: '/items/{id}', path: '/items/REDACTED', query: 'safe=1'};
      mock.module('../internal/runtime/mod', () => ({RT: {
        redact(raw, payload) {
          const spec = JSON.parse(raw);
          calls.push({spec, payload: [...payload]});
          const result = {kind: 'recorded', body: payload.toString('base64'), truncated: false};
          if (spec.operation === 'request_url') return JSON.stringify({kind: 'request_url', ...url});
          if (spec.kind === 'topic') return JSON.stringify(result);
          const captured = spec.capture ? (withheld ? {kind: 'withheld', reason: 'streaming'} : result) : null;
          return JSON.stringify(spec.kind === 'http'
            ? {kind: 'http', headers: spec.headers, body: captured}
            : {kind: 'grpc', metadata: spec.metadata, message: captured, trailers: spec.trailers});
        },
      }}));
      const {redactor} = await import('./mod');
      const sdk = redactor();
      const http = sdk.http('POST', '/items/private?safe=1');
      expect(Object.keys(http).sort()).toEqual(['request', 'requestUrl', 'response']);
      expect(http.requestUrl()).toEqual(url);
      expect(calls.at(-1)).toEqual({spec: {kind:'http', method:'POST', target:'/items/private?safe=1', operation:'request_url'}, payload: []});
      url = {route: null, path: null, query: null};
      expect(http.requestUrl()).toEqual(url);
      const safe = http.request({headers: pair, body: bytes});
      expect(safe).toEqual({headers: pair, body: {kind:'recorded', body: bytes, truncated:false}});
      expect(calls.at(-1)).toEqual({spec: {kind:'http', method:'POST', target:'/items/private?safe=1', operation:'exchange', response:false, headers:encoded, capture:true}, payload:[0,255]});
      safe.headers[0][1] = 'changed';
      expect(pair[0][1]).toBe('café');
      safe.body.body[0] = 42;
      expect([...bytes]).toEqual([0,255]);
      expect(http.response({headers: pair})).toEqual({headers: pair});
      expect(calls.at(-1).spec).toMatchObject({response:true, capture:false});
      expect(http.request({headers: [], body: new Uint8Array()}).body.kind).toBe('recorded');
      const files = createFileRegistry(create(FileDescriptorSetSchema, {file:[{
        name:'probe.proto', package:'probe', syntax:'proto3', messageType:[{name:'Message'}],
        service:[{name:'Check', method:[{name:'Run'}, {name:'Repeat', serverStreaming:true}, {name:'Join', clientStreaming:true}, {name:'Chat', clientStreaming:true, serverStreaming:true}].map(m => ({...m,inputType:'.probe.Message',outputType:'.probe.Message'}))}],
      }]}));
      for (const method of files.getService('probe.Check').methods) {
        const rpc = sdk.grpc(method);
        expect(Object.keys(rpc).sort()).toEqual(['request','response']);
        const safe = rpc.request({metadata:pair, message:bytes});
        expect(safe).toEqual({metadata:pair, message:{kind:'recorded',body:bytes,truncated:false}});
        expect(calls.at(-1)).toEqual({spec:{kind:'grpc', service:'probe.Check', method:method.name,
          client_streaming:['client_streaming','bidi_streaming'].includes(method.methodKind),
          server_streaming:['server_streaming','bidi_streaming'].includes(method.methodKind),
          operation:'exchange', response:false, metadata:encoded, trailers:[], capture:true},payload:[0,255]});
        safe.metadata[0][1] = 'changed';
        expect(pair[0][1]).toBe('café');
        safe.message.body[0] = 42;
        expect([...bytes]).toEqual([0,255]);
        const response = rpc.response({metadata:pair, trailers:pair});
        expect(response).toEqual({metadata:pair, trailers:pair});
        expect(calls.at(-1).spec).toMatchObject({response:true, capture:false, metadata:encoded, trailers:encoded});
        response.trailers[0][1] = 'changed';
        expect(pair[0][1]).toBe('café');
        expect([...bytes]).toEqual([0,255]);
        expect(rpc.response({metadata:[] })).toEqual({metadata:[]});
        withheld = true;
        expect(rpc.response({metadata:[],message:bytes}).message).toEqual({kind:'withheld',reason:'streaming'});
        withheld = false;
      }
      expect(sdk.topic('events').publish(bytes)).toEqual({kind:'recorded',body:bytes,truncated:false});
      expect(calls.at(-1)).toEqual({spec:{kind:'topic',name:'events',operation:'publish'},payload:[0,255]});
      const topic = sdk.topic('events');
      expect(Object.keys(topic).sort()).toEqual(['delivery','publish']);
      for (const original of [bytes, new Uint8Array()]) {
        const safe = topic.delivery('worker', original);
        expect(safe).toEqual({kind:'recorded',body:original,truncated:false});
        expect(calls.at(-1)).toEqual({spec:{kind:'topic',name:'events',operation:'delivery',subscription:'worker'},payload:[...original]});
        if (safe.body.length) safe.body[0] = 42;
        expect([...bytes]).toEqual([0,255]);
        topic.publish(original);
        expect(calls.at(-1)).toEqual({spec:{kind:'topic',name:'events',operation:'publish'},payload:[...original]});
      }
      `,
    ],
    cwd: import.meta.dir,
  });
  if (child.exitCode !== 0) {
    throw new Error(child.stdout.toString() + child.stderr.toString());
  }
  expect(child.exitCode).toBe(0);
});
