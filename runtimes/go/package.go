// Package encore provides application and request metadata for the Encore v1 Go framework.
//
// In a v1 app (encore.app), use [Meta] to inspect the running application
// and [CurrentRequest] to inspect the request being handled. See the
// [v1 metadata guide] for examples.
//
// For new projects or apps with encore.app.json, use the [Cloud SDK for Go]
// (sdk.encore.dev/v2). It works with your existing HTTP framework. To move
// a v1 app to the Cloud SDK, follow the [migration guide].
//
// [v1 metadata guide]: https://encore.dev/docs/v1/go/develop/metadata
// [Cloud SDK for Go]: https://encore.dev/docs/go
// [migration guide]: https://encore.dev/docs/migrate-from-v1
package encore
