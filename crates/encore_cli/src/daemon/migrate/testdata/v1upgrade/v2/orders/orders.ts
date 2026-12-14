import { api } from "@encore.dev/framework";
import { users } from "./encore_gen/clients/index.js";

export const place = api(
  { method: "POST", path: "/orders" },
  async ({ userId }: { userId: number }): Promise<{ customer: string }> => {
    const user = await users.api.get(userId);
    return { customer: user.name };
  },
);

export const recent = api(
  { method: "GET", path: "/orders/recent" },
  async (): Promise<{ ids: number[] }> => {
    return { ids: [] };
  },
);
