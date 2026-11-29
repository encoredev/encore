-- encore.app --
{"id": ""}

-- package.json --
{"name": "ts-test-app"}

-- svc/svc.ts --
import { api, Header } from "encore.dev/api";

export const dummy = api(
  { expose: true, method: "GET", path: "/dummy" },
  async (): Promise<Response> => {},
);

interface Response {
  message: string;
  updatedAt: Header<Date, "x-updated-at">;
}
