import {expect, test} from 'bun:test';
import type {DescMethod} from '@bufbuild/protobuf';
import type {Redactor} from './mod';

// The public adapter accepts library descriptors, not descriptor-shaped objects.
function descriptorTypes(sdk: Redactor, descriptor: DescMethod) {
  const grpc = sdk.grpc(descriptor);
  grpc.request({metadata: [], message: new Uint8Array()});
  grpc.response({metadata: [], trailers: []});
  // @ts-expect-error Requests do not accept trailers.
  grpc.request({metadata: [], trailers: []});
  // @ts-expect-error Exchanges require their metadata.
  grpc.request();
  // @ts-expect-error No chained metadata view.
  grpc.headers();
  const http = sdk.http('GET', '/items');
  const url: {route: string | null; path: string | null; query: string | null} =
    http.requestUrl();
  void url;
  http.request({headers: []});
  http.response({headers: [], body: new Uint8Array()});
  // @ts-expect-error No chained request view.
  http.request();
  // @ts-expect-error No chained header view.
  http.headers();
  sdk.grpc({
    // @ts-expect-error A method requires the full protobuf-es descriptor.
    parent: {typeName: 'probe.Check'},
    name: 'Run',
    methodKind: 'unary',
  });
}
void descriptorTypes;

const jsonRules = {
  rules: {
    json: {paths: [{entries: [{kind: {object_field: {field_name: 'token'}}}]}]},
  },
};
const protobufRules = {
  rules: {
    protobuf: {paths: [{elements: [{field_number: 1, field_type: 'string'}]}]},
  },
};

test('redacts copies using the configured policy and library descriptors', () => {
  const config = {
    environment: {
      app_id: 'app',
      env_name: 'test',
      env_type: 'development',
      cloud: 'local',
    },
    deployment: {
      hosted_services: [
        {
          name: 'app',
          routes: [
            {
              path: '/private/{id}',
              methods: ['POST'],
              endpoint: {
                name: 'private',
                recording: {
                  redaction: {
                    path_params: ['id'],
                    request_headers: ['user-agent'],
                    request: [jsonRules],
                    response: [jsonRules],
                  },
                },
              },
            },
            ...['Run', 'Repeat', 'Join', 'Chat'].map(name => ({
              path: `/probe.Check/${name}`,
              methods: ['POST'],
              endpoint: {
                name,
                recording: {
                  redaction: {
                    request: [protobufRules],
                    response: [protobufRules],
                  },
                },
              },
            })),
          ],
        },
      ],
    },
    infra: {
      resources: {
        pubsub_clusters: [
          {topics: [{encore_name: 'submitted', payload_redaction: jsonRules}]},
        ],
      },
    },
  };
  const child = Bun.spawnSync({
    cmd: [
      process.execPath,
      '-e',
      `
      import {create, createFileRegistry, fromBinary, toBinary} from '@bufbuild/protobuf';
      import {FileDescriptorSetSchema} from '@bufbuild/protobuf/wkt';
      import {redactor} from './mod';
      const files = createFileRegistry(create(FileDescriptorSetSchema, {
        file: [{
          name: 'probe.proto', package: 'probe', syntax: 'proto3',
          messageType: [{name: 'Message', field: [
            {name: 'token', number: 1, type: 9},
            {name: 'label', number: 2, type: 9},
          ]}],
          service: [{name: 'Check', method: [
            {name: 'Run'},
            {name: 'Repeat', serverStreaming: true},
            {name: 'Join', clientStreaming: true},
            {name: 'Chat', clientStreaming: true, serverStreaming: true},
          ].map(method => ({...method, inputType: '.probe.Message', outputType: '.probe.Message'}))}],
        }],
      }));
      const schema = files.getMessage('probe.Message');
      const protobuf = toBinary(schema, create(schema, {token: 'private', label: 'ok'}));
      const sdk = redactor();
      const grpc = files.getService('probe.Check').methods.map(method => {
        const rpc = sdk.grpc(method);
        const decode = payload => payload.kind === 'recorded'
          ? {...payload, body: fromBinary(schema, payload.body)} : payload;
        return [decode(rpc.request({metadata: [], message: protobuf}).message), decode(rpc.response({metadata: [], message: protobuf}).message)];
      });
      const http = sdk.http('POST', '/private/synthetic-secret');
      const original = 'synthetic-agent';
      const safe = http.request({headers: [['user-agent', original]]}).headers;
      const json = new TextEncoder().encode('{"token":"private","label":"ok"}');
      const decode = payload => payload.kind === 'recorded'
        ? {...payload, body: JSON.parse(new TextDecoder().decode(payload.body))} : payload;
      console.log(JSON.stringify({
        path: http.requestUrl().path,
        headers: safe,
        original: original,
        jsonOriginal: new TextDecoder().decode(json),
        protobufOriginal: fromBinary(schema, protobuf),
        bodies: [http.request({headers: [], body: json}).body, http.response({headers: [], body: json}).body, sdk.topic('submitted').publish(json)].map(decode),
        unknownTopic: sdk.topic('unknown').publish(json),
        unknownDelivery: sdk.topic('unknown').delivery('worker', json),
        grpc,
      }));
    `,
    ],
    cwd: import.meta.dir,
    env: {...process.env, ENCORE_RUNTIME_CONFIG: JSON.stringify(config)},
  });
  if (child.exitCode !== 0) {
    throw new Error(`${child.stdout.toString()}\n${child.stderr.toString()}`);
  }
  const recorded = {
    kind: 'recorded',
    body: {token: '[REDACTED]', label: 'ok'},
    truncated: false,
  };
  const protobufRecorded = {
    ...recorded,
    body: {...recorded.body, $typeName: 'probe.Message'},
  };
  const withheld = {kind: 'withheld', reason: 'streaming'};
  expect(
    JSON.parse(child.stdout.toString().trim().split('\n').at(-1)!),
  ).toEqual({
    path: '/private/REDACTED',
    headers: [['user-agent', '[REDACTED]']],
    original: 'synthetic-agent',
    jsonOriginal: '{"token":"private","label":"ok"}',
    protobufOriginal: {
      $typeName: 'probe.Message',
      token: 'private',
      label: 'ok',
    },
    bodies: [recorded, recorded, recorded],
    unknownTopic: {kind: 'omit'},
    unknownDelivery: {kind: 'omit'},
    grpc: [
      [protobufRecorded, protobufRecorded],
      [protobufRecorded, withheld],
      [withheld, protobufRecorded],
      [withheld, withheld],
    ],
  });
});
