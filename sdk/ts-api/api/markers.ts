// Markers: types that declare parameter locations and validation rules.
//
// These are compile-time types only. Encore's parser recognizes each by its
// declaration in this package rather than by structure, so each is an exported
// type branded with an optional property.

/**
 * Marks a request or response field to be sent in an HTTP header.
 *
 * Use `Header<"Accept-Language">` for a string header, or
 * `Header<number, "X-Count">` for another type. If no header name is given,
 * the field name is used.
 *
 * ```ts
 * interface GetParams {
 *   locale?: Header<"Accept-Language">;
 *   count: Header<number, "X-Count">;
 * }
 * ```
 */
export type Header<
  TypeOrName extends string | number | boolean | Date = string,
  Name extends string = '',
> = ([TypeOrName] extends [string] ? string : TypeOrName) & {
  readonly '~encore.header'?: [TypeOrName] extends [string] ? TypeOrName : Name;
};

/**
 * Marks a request field to be read from the URL query string.
 *
 * `Query<number>` uses the field name, while `Query<string[], "tag">` reads
 * repeated `tag` parameters. For `GET`, `HEAD`, and `DELETE` requests,
 * unmarked fields are read from the query string automatically.
 */
export type Query<
  TypeOrName extends
    | string
    | string[]
    | number
    | number[]
    | boolean
    | boolean[]
    | Date
    | Date[] = string,
  Name extends string = '',
> = ([TypeOrName] extends [string] ? string : TypeOrName) & {
  readonly '~encore.query'?: [TypeOrName] extends [string] ? TypeOrName : Name;
};

/**
 * Marks a request or response field to be sent as an HTTP cookie, e.g.
 * `Cookie<"session">` or `Cookie<number, "visits">`.
 *
 * In requests, this reads the cookie value. In responses, it sets a
 * `Set-Cookie` header using either a plain value or
 * `Cookie<CookieWithOptions, "name">` to configure cookie attributes.
 *
 * ```ts
 * interface LoginResponse {
 *   session: Cookie<CookieWithOptions, "session">;
 * }
 * return { session: { value: token, httpOnly: true, secure: true, maxAge: 3600 } };
 * ```
 */
export type Cookie<
  TypeOrName extends
    | string
    | number
    | boolean
    | Date
    | CookieWithOptions<string | number | boolean | Date> = string,
  Name extends string = '',
> = ([TypeOrName] extends [string] ? string : TypeOrName) & {
  readonly '~encore.cookie'?: [TypeOrName] extends [string] ? TypeOrName : Name;
};

/** A response cookie value along with `Set-Cookie` attributes. */
export interface CookieWithOptions<T = string> {
  value: T;
  expires?: Date;
  sameSite?: 'Strict' | 'Lax' | 'None';
  domain?: string;
  path?: string;
  /** Lifetime in seconds; `0` or a negative value expires the cookie immediately. */
  maxAge?: number;
  secure?: boolean;
  httpOnly?: boolean;
  partitioned?: boolean;
}

/**
 * Marks a response field as the HTTP status code (for example,
 * `status: HttpStatus` set to `HttpStatus.Created` or any integer from 100
 * to 599). The field is omitted from the response body. Responses without an
 * `HttpStatus` field (or with value `0`) default to `200`.
 */
export type HttpStatus = number & {readonly '~encore.http_status'?: true};

/** Common HTTP status codes for use with {@link HttpStatus} fields. */
export const HttpStatus = {
  OK: 200,
  Created: 201,
  Accepted: 202,
  NoContent: 204,
  MovedPermanently: 301,
  Found: 302,
  SeeOther: 303,
  NotModified: 304,
  TemporaryRedirect: 307,
  PermanentRedirect: 308,
  BadRequest: 400,
  Unauthorized: 401,
  Forbidden: 403,
  NotFound: 404,
  Conflict: 409,
  Gone: 410,
  UnprocessableEntity: 422,
  TooManyRequests: 429,
  InternalServerError: 500,
  NotImplemented: 501,
  ServiceUnavailable: 503,
} as const;

// Validation rules. Failing any rule returns HTTP 400 (invalid_argument).
//
//   interface Params {
//     limit?: Query<number> & Min<1> & Max<100>;
//     email: string & IsEmail;
//   }

/** Validates that a number is at least `N`. */
export type Min<N extends number> = {readonly '~encore.min'?: N};

/** Validates that a number is at most `N`. */
export type Max<N extends number> = {readonly '~encore.max'?: N};

/** Validates that a string or array has length at least `N`. */
export type MinLen<N extends number> = {readonly '~encore.min_len'?: N};

/** Validates that a string or array has length at most `N`. */
export type MaxLen<N extends number> = {readonly '~encore.max_len'?: N};

/** Validates that a string is a valid email address. */
export type IsEmail = {readonly '~encore.is_email'?: true};

/** Validates that a string is an absolute URL. */
export type IsURL = {readonly '~encore.is_url'?: true};

/** Validates that a string starts with `S`. */
export type StartsWith<S extends string> = {
  readonly '~encore.starts_with'?: S;
};

/** Validates that a string ends with `S`. */
export type EndsWith<S extends string> = {
  readonly '~encore.ends_with'?: S;
};

/** Validates that a string matches the regular expression `S`. */
export type MatchesRegexp<S extends string> = {
  readonly '~encore.matches_regexp'?: S;
};
