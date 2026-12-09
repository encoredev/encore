// Package fixture is the server every service of the fixture app runs. It
// says who it is and what reached it, calls another service on
// /<name>/call/<other>, queries its database on /<name>/sql, shows its
// runtime config on /<name>/config, and drains on SIGTERM.
//
// It finds the other services and its database in its runtime config, as the
// SDK does, and marks its calls with the auth method the config names. It
// prints a line in the Encore log format on stdout for every request, with
// the trace context the request came with, and passes that context on to the
// services it calls. Its other lines are plain text on stderr.
package fixture

import (
	"context"
	"encoding/json/v2"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"os/signal"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// Serve runs the service the supervisor started this process for, until
// SIGTERM.
func Serve() {
	name := os.Getenv("ENCORE_SERVICE")
	addr := os.Getenv("ENCORE_LISTEN_ADDR")
	raw := os.Getenv("ENCORE_RUNTIME_CONFIG")
	cfg, err := readConfig(raw)
	if err != nil {
		log.Fatalf("%s: reading ENCORE_RUNTIME_CONFIG: %v", name, err)
	}
	host, _ := os.Hostname()
	srv := &http.Server{Addr: addr, Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		logRequest(r)
		if r.URL.Path == "/"+name+"/config" {
			fmt.Fprint(w, raw)
			return
		}
		if r.URL.Path == "/"+name+"/sql" {
			db, ok := cfg.databases[name]
			if !ok {
				http.Error(w, "the runtime config has no database "+name, http.StatusNotFound)
				return
			}
			got, err := query(db, "select current_user || ' ' || current_database()")
			if err != nil {
				http.Error(w, err.Error(), http.StatusBadGateway)
				return
			}
			fmt.Fprintf(w, "%s on %s queried as %s\n", name, host, got)
			return
		}
		if other, ok := strings.CutPrefix(r.URL.Path, "/"+name+"/call/"); ok {
			status, body, err := call(cfg, other, r.Header.Get("traceparent"))
			if err != nil {
				http.Error(w, err.Error(), http.StatusBadGateway)
				return
			}
			fmt.Fprintf(w, "%s on %s called %s: %d\n%s", name, host, other, status, body)
			return
		}
		var headers []string
		for k, v := range r.Header {
			k = strings.ToLower(k)
			if strings.HasPrefix(k, "x-") || k == "traceparent" {
				headers = append(headers, k+"="+strings.Join(v, ","))
			}
		}
		sort.Strings(headers)
		fmt.Fprintf(w, "%s on %s: %s %s host=%s %s\n", name, host, r.Method, r.URL.Path, r.Host, strings.Join(headers, " "))
	})}
	go func() {
		log.Printf("%s listening on %s", name, addr)
		if err := srv.ListenAndServe(); err != http.ErrServerClosed {
			log.Fatal(err)
		}
	}()
	sig := make(chan os.Signal, 1)
	signal.Notify(sig, syscall.SIGTERM, syscall.SIGINT)
	<-sig
	log.Printf("%s draining", name)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = srv.Shutdown(ctx)
	log.Printf("%s stopped", name)
}

// logRequest prints a line in the Encore log format on stdout for r, in the
// trace of its traceparent.
func logRequest(r *http.Request) {
	line := map[string]any{"level": "info", "message": "handled " + r.Method + " " + r.URL.Path}
	// version-trace_id-span_id-flags
	if parts := strings.Split(r.Header.Get("traceparent"), "-"); len(parts) == 4 {
		line["trace_id"], line["span_id"] = parts[1], parts[2]
		if flags, err := strconv.ParseUint(parts[3], 16, 8); err == nil {
			line["sampled"] = flags&1 == 1
		}
	}
	text, _ := json.Marshal(line)
	_, _ = os.Stdout.Write(append(text, '\n'))
}

// call asks other for /<other>/hello at its base URL, in the trace of
// traceparent, and returns the status and body of its answer.
func call(cfg config, other, traceparent string) (int, string, error) {
	base, ok := cfg.services[other]
	if !ok {
		return 0, "", fmt.Errorf("the runtime config has no base URL for %s", other)
	}
	req, err := http.NewRequest(http.MethodGet, base+"/"+other+"/hello", nil)
	if err != nil {
		return 0, "", err
	}
	// The SDK names the method it signed a call with. The noop method a
	// service is handed adds nothing else.
	if cfg.auth != "" {
		req.Header.Set("x-encore-meta-svc-auth-method", cfg.auth)
	}
	if traceparent != "" {
		req.Header.Set("traceparent", traceparent)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return 0, "", err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	return resp.StatusCode, string(body), err
}
