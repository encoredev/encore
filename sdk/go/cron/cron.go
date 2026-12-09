// Package cron provides support for cron jobs: recurring tasks that run on a
// schedule.
//
// For more information, see https://encore.dev/docs/develop/cron-jobs.
package cron

// NewJob defines a new cron job. Encore's parser recognizes this call
// statically and provisions the cron job on deploy.
//
// Locally, a cron job runs on schedule only when RunIn.Local is true and an
// Encore session (such as `encore run`) is active; developers can also
// override local scheduling per checkout. To trigger a job manually during
// development, run `encore cron trigger <id>` or send a request directly to
// its path.
//
// The id argument uniquely identifies the cron job. If you later move the
// declaration to another package, Encore uses this ID to recognize it as the
// same job. IDs must be kebab-case, at most 63 characters long, start with a
// letter, and end with a letter or digit.
//
// All fields in jobConfig must be constant literals, because Encore parses
// them statically rather than evaluating them at runtime.
//
// When a job is due, Encore sends an HTTP POST request to jobConfig.Path on
// the declaring service. Register your HTTP handler using the returned Job's
// Path field so the route and cron job stay in sync:
//
//	import "sdk.encore.dev/v2/cron"
//
//	// Send a welcome email to everyone who signed up in the last two hours.
//	var welcomeEmail = cron.NewJob("welcome-email", cron.JobConfig{
//		Title: "Send welcome emails",
//		Path:  "/internal/welcome-email",
//		Every: 2 * cron.Hour,
//	})
//
//	mux.HandleFunc("POST "+welcomeEmail.Path, sendWelcomeEmail)
//
// Each execution includes an idempotency key in [IdempotencyKeyHeader], which
// stays identical across retries of the same run so handlers can deduplicate
// work:
//
//	func sendWelcomeEmail(w http.ResponseWriter, r *http.Request) {
//		key := r.Header.Get(cron.IdempotencyKeyHeader)
//		// ...
//	}
//
// [TriggerHeader] indicates why the run occurred ("scheduled" or "manual").
// Gateways strip both headers from external client requests so only Encore can
// set them.
func NewJob(id string, jobConfig JobConfig) *Job {
	return &Job{
		ID:       id,
		Title:    jobConfig.Title,
		Path:     jobConfig.Path,
		Every:    jobConfig.Every,
		Schedule: jobConfig.Schedule,
		RunIn:    jobConfig.RunIn,
	}
}

// IdempotencyKeyHeader is the HTTP header carrying a run's idempotency key.
// The key stays the same across retries of the same cron execution.
const IdempotencyKeyHeader = "X-Encore-Cron-Execution"

// TriggerHeader is the HTTP header indicating why a cron job ran: "scheduled"
// for a scheduled run, or "manual" for a manually triggered run.
const TriggerHeader = "X-Encore-Cron-Trigger"

// JobConfig configures a cron job.
//
// All fields in JobConfig must be constant literals, because Encore parses
// them statically rather than evaluating them at runtime.
type JobConfig struct {
	// Title is a short human-readable description of the cron job, such as
	// "Send welcome emails".
	Title string

	// Path is the HTTP path on the declaring service that Encore calls with a
	// POST request on each execution (for example, "/internal/cleanup"). It
	// must start with "/".
	Path string

	// Every specifies how often the cron job runs.
	// You must specify either Every or Schedule, but not both.
	//
	// To ensure a consistent interval, Every must divide 24 hours evenly.
	// For example, 10 * cron.Minute and 6 * cron.Hour are valid, whereas
	// 7 * cron.Hour is rejected at compile time.
	Every Duration

	// Schedule specifies when the cron job runs using a standard cron
	// expression. You must specify either Every or Schedule, but not both.
	//
	// For more information on cron expressions, see
	// https://en.wikipedia.org/wiki/Cron.
	Schedule string

	// Tags attach key-value metadata to this cron job for policy evaluation
	// (for example, {"data": "pci"}). Keys and values must contain only
	// lowercase letters, digits, "_", and "-", up to 63 characters, and keys
	// must start with a letter. Keys starting with "encore" are reserved. Up
	// to 32 tags are allowed. Tags are parsed statically, so the map must be a
	// literal of string literals; they are not visible at runtime.
	Tags map[string]string

	// RunIn specifies which environments automatically schedule this job,
	// written as a constant literal (for example, cron.RunIn{Local: true}).
	RunIn RunIn
}

// RunIn controls which environments schedule a cron job automatically.
// Deployed environments always schedule jobs; local environments only schedule
// a job when Local is true.
//
// All fields must be constant literals because Encore parses them statically.
type RunIn struct {
	// Local enables automatic scheduling on a developer's machine while a
	// local session (such as `encore run`) is active. Developers can override
	// this setting per checkout.
	Local bool
}

// Job represents a declared cron job and exposes its configuration at runtime.
type Job struct {
	ID       string
	Title    string
	Path     string
	Every    Duration
	Schedule string
	// RunIn reports where the job is declared to run on schedule. Locally, a
	// developer can override this setting.
	RunIn RunIn
}

// Duration represents a cron execution interval in seconds.
// Construct intervals using constant expressions, such as:
//
//	cron.Hour + 30*cron.Minute // 90 minutes
type Duration int64

const (
	Minute Duration = 60
	Hour   Duration = 60 * Minute
)
