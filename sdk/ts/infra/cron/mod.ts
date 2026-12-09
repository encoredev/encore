import {DurationString} from '../types/mod';

/**
 * Header containing a cron run's idempotency key. The value stays the same
 * across retries of the same execution, so a job that must not run its side
 * effects twice can deduplicate using this key:
 *
 * ```ts
 * app.post('/internal/cleanup', (req, res) => {
 *   const key = req.get(IDEMPOTENCY_KEY_HEADER);
 *   // ...
 * });
 * ```
 *
 * Only Encore sets this header; gateways strip it from external client
 * requests. Run `encore cron trigger <name>` to execute a job immediately
 * during local development. Jobs declared with `runIn: {local: true}` also run
 * on schedule while a local session is active.
 */
export const IDEMPOTENCY_KEY_HEADER = 'x-encore-cron-execution';

/**
 * Header indicating what triggered a cron run: `"scheduled"` when the job ran
 * on its schedule, or `"manual"` when triggered manually.
 */
export const TRIGGER_HEADER = 'x-encore-cron-trigger';

export class CronJob {
  readonly name: string;
  /**
   * The cron job configuration as declared in source code. Read-only because
   * Encore reads the schedule and target path statically from the declaration.
   */
  readonly cfg: Readonly<CronJobConfig>;
  constructor(name: string, cfg: CronJobConfig) {
    this.name = name;
    // Frozen at runtime as well as typed `readonly`, so mutations throw even
    // when running without TypeScript type checking.
    this.cfg = Object.freeze({...cfg});
    Object.freeze(this);
  }
}

/**
 * Configuration for a cron job: the endpoint path to call and its schedule.
 *
 * When the job is due, Encore sends a `POST` request to `path` on the service
 * that declares the job. All configuration fields must be string/boolean
 * literals because Encore parses them statically from source code.
 */
export type CronJobConfig = {
  /** The endpoint path on the declaring service to `POST` to, starting with `/`. */
  path: string;
  title?: string;
  /**
   * Classification tags for policies, written as string literals (for example,
   * `{data: "pci"}`). Keys and values may contain lowercase letters, digits,
   * `_`, and `-`, up to 63 characters. Keys must start with a letter and cannot
   * start with `encore` (which is reserved). At most 32 tags are allowed.
   */
  tags?: Record<string, string>;
  /** Controls which environment types run this job on schedule. */
  runIn?: CronJobRunIn;
} & ({every: DurationString} | {schedule: string});

/**
 * Controls which environment types run a cron job on schedule. Cron jobs always
 * run in deployed environments; locally they only run when `local` is `true`.
 */
export type CronJobRunIn = {
  /**
   * Whether the job also runs on schedule during local development (for example
   * while `encore run` is active). Defaults to `false`, and developers can
   * override it per local checkout.
   */
  local?: boolean;
};
