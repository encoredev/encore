import { api } from "@encore.dev/framework";
import { CallError } from "@encore.dev/sdk/clients";
import { users } from "./encore_gen/clients/index.js";

interface Order {
  id: number;
  item: string;
}

const orders: Order[] = [];

/** Place takes an order. */
export const place = api(
  { method: "POST", path: "/orders" },
  async (p: { item: string }): Promise<Order> => {
    const order = { id: orders.length + 1, item: p.item };
    orders.push(order);
    return order;
  },
);

/** Customers says how many users there are to take orders from, asking the
 * users service's private count endpoint with its generated client. */
export const customers = api(
  { method: "GET", path: "/orders/customers" },
  async (): Promise<{ customers: number }> => {
    const { users: count } = await users.api.count();
    return { customers: count };
  },
);

/** List lists the orders. */
export const list = api(
  { method: "GET", path: "/orders" },
  async (): Promise<{ orders: Order[] }> => ({ orders }),
);

interface Streams {
  chat: string[];
  sum: number;
  countdown: number[];
  refused: string;
}

/** Streams calls each of the users service's streams with its client. */
export const streams = api(
  { method: "GET", path: "/orders/streams" },
  async (): Promise<Streams> => {
    const chat = await users.api.chat("go", { name: "ada", xToken: "t" });
    const said: string[] = [];
    await chat.send({ text: "hi" });
    for await (const msg of chat) {
      said.push(`${msg.from}: ${msg.text}`);
      if (said.length === 2) break;
      await chat.send({ text: "bye" });
    }

    const sum = await users.api.sum();
    for (const n of [40, 2, 0]) await sum.send(n);
    const { total } = await sum.response();

    const countdown: number[] = [];
    for await (const n of await users.api.countdown({ from: 3 })) countdown.push(n);

    // The error chat fails with, which closes the stream.
    const refused = await users.api
      .chat("go")
      .then((stream) => stream.recv())
      .then(
        () => "",
        (err) => (err instanceof CallError ? `${err.code}: ${err.message}` : String(err)),
      );
    return { chat: said, sum: total, countdown, refused };
  },
);
