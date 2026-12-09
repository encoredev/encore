import type { IncomingMessage, ServerResponse } from "node:http";
import {
  api,
  APIError,
  ErrCode,
  HttpStatus,
  type Cookie,
  type CookieWithOptions,
  type Header,
  type Query,
  type MinLen,
  type IsEmail,
} from "@encore.dev/framework";

/** A user. */
export interface User {
  id: number;
  name: string;
  email: string;
  created: Date;
}

const users = new Map<number, User>();
let nextId = 1;

interface CreateParams {
  name: string & MinLen<1>;
  email: string & IsEmail;
}

interface Created extends User {
  /** 201 Created. */
  status: HttpStatus;
}

/** Create adds a user. Its request body holds at most 1 KiB. */
export const create = api(
  { method: "POST", path: "/users", bodyLimit: 1024 },
  async (p: CreateParams): Promise<Created> => {
    const user = { id: nextId++, name: p.name, email: p.email, created: new Date() };
    users.set(user.id, user);
    return { ...user, status: HttpStatus.Created };
  },
);

interface LoginResponse {
  session: Cookie<CookieWithOptions, "session">;
  name: string;
}

/** Login sets a session cookie, which traces leave out. */
export const login = api(
  { method: "POST", path: "/login", sensitive: true },
  async (): Promise<LoginResponse> => ({
    session: { value: "s3cr3t", httpOnly: true, path: "/", maxAge: 3600 },
    name: "grace",
  }),
);

/** File echoes the rest of its path. */
export const file = api(
  { method: "GET", path: "/files/*path" },
  async (p: { path: string }): Promise<{ path: string }> => ({ path: p.path }),
);

interface GetParams {
  id: number;
  locale?: Header<"Accept-Language">;
}

interface GetResponse {
  user: User;
  greeting: string;
  language: Header<"Content-Language">;
}

/** Get returns a user, greeted in the caller's language. */
export const get = api(
  { method: "GET", path: "/users/:id" },
  async (p: GetParams): Promise<GetResponse> => {
    const user = users.get(p.id);
    if (!user) {
      throw new APIError(ErrCode.NotFound, `no user ${p.id}`);
    }
    const sv = p.locale?.startsWith("sv") ?? false;
    return {
      user,
      greeting: `${sv ? "Hej" : "Hello"}, ${user.name}`,
      language: sv ? "sv" : "en",
    };
  },
);

interface SearchParams {
  q?: Query<string>;
  limit?: number;
}

/** Search finds users by name. */
export const search = api(
  { method: "GET", path: "/users" },
  async (p: SearchParams): Promise<{ users: User[] }> => {
    const found = [...users.values()].filter((u) => !p.q || u.name.includes(p.q));
    return { users: found.slice(0, p.limit ?? 10) };
  },
);

/** Hook takes a webhook as it comes. */
export const hook = api.raw(
  { method: "POST", path: "/hook" },
  async (req: IncomingMessage, resp: ServerResponse) => {
    resp.writeHead(200, { "Content-Type": "text/plain" });
    resp.end("hooked\n");
  },
);

/** Count counts the users. It is private, for the app's other services, at
 * the path and methods an endpoint gets by default: /users.count, GET and
 * POST. */
export const count = api({}, async (): Promise<{ users: number }> => ({
  users: users.size,
}));

/** Purge removes every user; not exposed. */
export const purge = api({}, async (): Promise<void> => {
  users.clear();
});

interface TagParams {
  meta: Record<string, unknown>;
}

/** Tag says what a body's object holds: its own keys, and whether it has an
 * `admin` member, its own or its prototype's. A member named `__proto__` is
 * a member, as `JSON.parse` makes it, not the object's prototype. */
export const tag = api(
  { method: "POST", path: "/tags" },
  async (p: TagParams): Promise<{ admin: boolean; keys: string[] }> => ({
    admin: "admin" in p.meta,
    keys: Object.keys(p.meta).sort(),
  }),
);

const SEEN = new Date(Date.UTC(2026, 0, 2, 15, 4, 5));

interface Remembered {
  token: Cookie<"token">;
  seen: Cookie<Date, "seen">;
  note: Cookie<"note">;
}

/** Remember sets cookies: one whose value holds `+`, `/` and `=`, a date,
 * and one whose value a cookie can't hold as it is. */
export const remember = api(
  { method: "POST", path: "/remember" },
  async (): Promise<Remembered> => ({ token: "abc+/==", seen: SEEN, note: "a b;c%" }),
);

interface RecallParams {
  token: Cookie<"token">;
  seen: Cookie<Date, "seen">;
  note: Cookie<"note">;
}

/** Recall reads back the cookies remember set: its token and note, and
 * whether its date is the one set. */
export const recall = api(
  { method: "GET", path: "/recall" },
  async (p: RecallParams): Promise<{ token: string; seen_as_set: boolean; note: string }> => ({
    token: p.token,
    seen_as_set: p.seen.getTime() === SEEN.getTime(),
    note: p.note,
  }),
);

interface ChatParams {
  room: string;
  name?: string;
  /** A header, which a page passes as a WebSocket subprotocol. */
  token?: Header<"X-Token">;
}

interface ChatPost {
  text: string & MinLen<1>;
}

interface ChatMessage {
  from: string;
  text: string;
}

/** Chat answers each message with one. */
export const chat = api.streamInOut<ChatParams, ChatPost, ChatMessage>(
  { path: "/chat/:room" },
  async (p, stream) => {
    if (!p.token) throw APIError.unauthenticated("a token is needed");
    for await (const post of stream) {
      await stream.send({ from: `${p.name ?? ""}@${p.room}`, text: post.text });
    }
  },
);

/** Sum adds up the numbers it is sent, until it is sent a zero. */
export const sum = api.streamIn<number, { total: number }>(
  { path: "/sum" },
  async (stream) => {
    let total = 0;
    for await (const n of stream) {
      if (n === 0) break;
      total += n;
    }
    return { total };
  },
);

/** Countdown counts down to one. */
export const countdown = api.streamOut<{ from: number }, number>(
  { path: "/countdown" },
  async (p, stream) => {
    for (let i = p.from; i > 0; i--) await stream.send(i);
  },
);
