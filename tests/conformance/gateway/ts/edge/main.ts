// The app's gateway, served with three Middleware.
//
// `Authenticate` takes a bearer token, `alice-token` or `bob-token`, tells the
// service who the request is for in `x-user`, and answers the others 401.
// `Moved` answers a route that moved with a redirect. `Billing` logs each
// request once it is done, with who it was for.

import * as gateway from '@encore.dev/sdk/gateway';
import {ErrCode, match} from '@encore.dev/sdk/gateway';
import log from '@encore.dev/sdk/log';

const USERS: Record<string, string> = {
  'alice-token': 'alice',
  'bob-token': 'bob',
};

class Authenticate implements gateway.Middleware {
  onRequest(req: gateway.Request) {
    const token = (req.header('authorization') ?? '').replace(/^Bearer /, '');
    const user = USERS[token];
    if (user === undefined) {
      return gateway.reject(ErrCode.Unauthenticated, 'missing or unknown token');
    }
    // Replaces whatever the client sent.
    req.setHeader('x-user', user);
    req.setAttributes({'user.id': user});
  }
}

const moved: gateway.Middleware = {
  name: 'moved',
  match: match.path('/users/old'),
  onRequest: () => gateway.respond(308, {location: '/users/me'}),
};

class Billing implements gateway.Middleware {
  onComplete(done: gateway.Completed) {
    log.info(
      `billed ${done.request.header('x-user') ?? 'no one'} for ` +
        `${done.request.method} ${done.request.path}: ${done.status} in ` +
        `${done.durationMs.toFixed(1)}ms`,
    );
  }
}

await gateway.serve(new Authenticate(), moved, new Billing());
