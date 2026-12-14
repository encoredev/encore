import { api } from "encore.dev/api";

export const get = api(
  { expose: true, method: "GET", path: "/users/:id" },
  async ({ id }: { id: number }): Promise<{ id: number; name: string }> => {
    return { id, name: "ada" };
  },
);

export const health = api(
  { expose: true, method: "GET", path: "/users/health" },
  async (): Promise<{ ok: boolean }> => {
    return { ok: true };
  },
);
