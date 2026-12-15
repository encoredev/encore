# @encore.dev/frontend

The runtime of the Gateway Clients Encore generates for a frontend
(`encore_gen/gateway/<gateway>.ts`): requests, auth headers, `APIError`,
Server-Sent Events, GraphQL subscriptions and the streams of Encore's API
framework. It runs in the browser and on
the server, and has no dependencies. See the
[documentation](https://encore.dev/docs/ts).

The Encore CLI generates the clients: see
[`@encore.dev/sdk`](https://www.npmjs.com/package/@encore.dev/sdk) for
installing it and for setting up AI coding agents.

Install the version of your Encore CLI (see `encore version`), for example:

```sh
npm install @encore.dev/frontend@2.0.0-beta.15
```

Then construct the generated client with its gateway's URL:

```ts
import { Client } from "./encore_gen/gateway/api";

export const client = new Client({ baseURL: import.meta.env.VITE_ENCORE_GATEWAY_URL_API });
```
