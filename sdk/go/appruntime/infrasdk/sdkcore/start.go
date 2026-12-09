package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

import (
	"sync"
	"time"

	"sdk.encore.dev/v2/appruntime/shared/appconf"
	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
)

// What runs when the app starts: the runtime, and what can't start on first
// use, as a subscription isn't used, only handed messages.

var (
	startMu    sync.Mutex
	started    bool
	startFns   []func()
	startNames []string
	warnTimer  *time.Timer
)

// startWarnAfter is how long after the first thing registers to start the
// app has to call Start before it is warned that it has not.
const startWarnAfter = 10 * time.Second

// OnStart registers fn to run when the app calls [Start], or runs it now if
// it has. name says what fn starts, for the warning logged under Encore when
// the app does not call Start in time.
func OnStart(name string, fn func()) {
	startMu.Lock()
	if started {
		startMu.Unlock()
		if appconf.UnderEncore() && !TestScopesEnabled() {
			fn()
		}
		return
	}
	startFns = append(startFns, fn)
	startNames = append(startNames, name)
	if warnTimer == nil && appconf.UnderEncore() && encoreenv.Get("ENCORE_TEST") == "" {
		warnTimer = time.AfterFunc(startWarnAfter, warnNotStarted)
	}
	startMu.Unlock()
}

func warnNotStarted() {
	startMu.Lock()
	defer startMu.Unlock()
	if started {
		return
	}
	Log(LogWarn, "sdk.encore.dev/v2", "the app has not called encore.Start(): its subscriptions are not handling messages", map[string]any{
		"subscriptions": append([]string(nil), startNames...),
	})
}

// Start starts the runtime and what was registered with [OnStart], and tells
// the runtime the app's subscriptions are started, for it to warn of those
// without a handler. Later calls do nothing. Outside Encore there is nothing
// to start, and in test mode nothing is started: a test hands a subscription
// what it published itself (encoretest.Deliver).
func Start() {
	startMu.Lock()
	if started {
		startMu.Unlock()
		return
	}
	started = true
	fns := startFns
	startFns, startNames = nil, nil
	if warnTimer != nil {
		warnTimer.Stop()
	}
	startMu.Unlock()

	if !appconf.UnderEncore() {
		return
	}
	rt := Get()
	if TestScopesEnabled() {
		return
	}
	for _, fn := range fns {
		fn()
	}
	C.encore_pubsub_subscriptions_started(rt.h)
}
