import { Service, middleware } from "@encore.dev/framework";

// Every endpoint's response says who served it.
const servedBy = middleware(async (req, next) => {
  const resp = await next(req);
  resp.header.set("X-Served-By", "users");
  return resp;
});

export default new Service({ middlewares: [servedBy] });
