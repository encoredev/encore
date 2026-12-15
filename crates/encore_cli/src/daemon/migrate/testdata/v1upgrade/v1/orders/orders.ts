import { api } from "encore.dev/api";
import { users } from "~encore/clients";

export const place = api(
  { expose: true, method: "POST", path: "/orders" },
  async ({ userId }: { userId: number }): Promise<{ customer: string }> => {
    const user = await users.get({ id: userId });
    return { customer: user.name };
  },
);

export const recent = api(
  { expose: true, method: "GET", path: "/orders/recent" },
  async (): Promise<{ ids: number[] }> => {
    return { ids: [] };
  },
);
