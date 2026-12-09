// Package appruntime provides internal functionality for use by
// Encore to run Encore applications. Packages within this directory
// are intended exclusively for use by the Encore compiler and by the
// API framework module (encore.dev), which layers endpoints, auth
// handlers and middleware on top of this SDK. They should not be
// called directly from Encore applications. The APIs can change at
// any time.
//
// This tree deliberately sits outside internal/: Go's internal rule is
// module-path-based, so encore.dev — a separate module — could not
// reach it otherwise. The naming mirrors encore.dev/appruntime, whose
// packages serve the same "semi-public plumbing" role.
package appruntime
