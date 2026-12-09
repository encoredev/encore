// Runs the command in its arguments with the runtime config of a service
// calling `catalog`, at a free port of this host that the test's mock of
// catalog listens on (CATALOG_PORT): the runtime reads its config when it
// starts, from the process's environment.

import {spawn} from 'node:child_process';
import {createServer} from 'node:net';

const port = await new Promise((resolve, reject) => {
  const srv = createServer();
  srv.once('error', reject);
  srv.listen(0, '127.0.0.1', () => {
    const {port} = srv.address();
    srv.close(() => resolve(port));
  });
});

const config = {
  environment: {
    app_id: 'test-app',
    app_slug: 'test-app',
    env_id: 'test-env',
    env_name: 'test',
    env_type: 'development',
    cloud: 'local',
  },
  deployment: {
    deploy_id: 'test-deploy',
    hosted_services: [{name: 'orders'}],
    service_discovery: {
      services: {catalog: {base_url: `http://127.0.0.1:${port}/catalog`}},
    },
  },
};

const [command, ...args] = process.argv.slice(2);
const child = spawn(command, args, {
  stdio: 'inherit',
  env: {
    ...process.env,
    CATALOG_PORT: String(port),
    ENCORE_TEST: '0',
    ENCORE_RUNTIME_CONFIG: JSON.stringify(config),
  },
});
child.on('exit', code => process.exit(code ?? 1));
