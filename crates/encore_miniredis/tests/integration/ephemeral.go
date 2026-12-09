package main

// Start a real Redis and an encore-miniredis, each on a random port.

import (
	"bufio"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

const (
	localSrc            = "./redis_src/"
	redisExecutable     = "redis-server"
	miniredisExecutable = "encore-miniredis-server"
)

type ephemeral exec.Cmd

// pair starts a real Redis and an encore-miniredis with the same config, and
// stops both when the test ends. It returns the address of each.
func pair(t testing.TB, config string) (realAddr, miniAddr string) {
	t.Helper()
	real, realAddr := runRedis(config)
	t.Cleanup(real.Close)
	mini, miniAddr := runMiniredis(config)
	t.Cleanup(mini.Close)
	return realAddr, miniAddr
}

// pairTLS is pair, with both servers taking only TLS connections that present
// a client certificate.
func pairTLS(t testing.TB) (realAddr, miniAddr string) {
	t.Helper()
	certs := `
		tls-cert-file ../../testdata/server.crt
		tls-key-file ../../testdata/server.key
		tls-ca-cert-file ../../testdata/ca.crt
	`
	port := arbitraryPort()
	real, _ := runRedis(fmt.Sprintf("tls-port %d\n%s", port, certs))
	t.Cleanup(real.Close)
	mini, miniAddr := runMiniredis("tls-port 0\n" + certs)
	t.Cleanup(mini.Close)
	return fmt.Sprintf("127.0.0.1:%d", port), miniAddr
}

func authConfig(passwd string) string {
	return fmt.Sprintf("requirepass %s", passwd)
}

func userAuthConfig(users map[string]string) string {
	acls := "user default on -@all +hello\n"
	for user, pass := range users {
		acls += fmt.Sprintf("user %s on +@all ~* >%s\n", user, pass)
	}
	return acls
}

// Redis won't run a cluster node with the cluster bus unauthenticated unless
// told the port is reachable only by trusted hosts, which a test's is.
const clusterConfig = "cluster-enabled yes\ncluster-config-file nodes.conf\ncluster-bus-port-protected-mode no"

// runRedis starts a memory-only Redis, preferring the one ./get_redis.sh
// builds into ./redis_src.
func runRedis(extraConfig string) (*ephemeral, string) {
	port := arbitraryPort()

	absSrc, err := filepath.Abs(localSrc)
	if err != nil {
		panic(err)
	}
	os.Setenv("PATH", fmt.Sprintf("%s:%s", absSrc, os.Getenv("PATH")))

	c := exec.Command(redisExecutable, "-")
	// Redis takes its string collation from the locale, which Lua's string
	// comparison uses. The official image runs in the C locale, and so does
	// encore-miniredis's Lua.
	c.Env = append(os.Environ(), "LC_ALL=C")
	stdin, err := c.StdinPipe()
	if err != nil {
		panic(err)
	}
	fmt.Fprintf(stdin, "port %d\nbind 127.0.0.1\nappendonly no\nsave \"\"\n%s", port, extraConfig)
	stdin.Close()
	if err := c.Start(); err != nil {
		panic(fmt.Sprintf("starting %s: %s", redisExecutable, err))
	}

	addr := fmt.Sprintf("127.0.0.1:%d", port)

	timeout := time.Now().Add(1 * time.Second)
	for time.Now().Before(timeout) {
		conn, err := net.Dial("tcp", addr)
		if err != nil {
			time.Sleep(1 * time.Millisecond)
			continue
		}
		conn.Close()
		e := ephemeral(*c)
		return &e, addr
	}
	panic(fmt.Sprintf("%s: no connection on port %d", redisExecutable, port))
}

// runMiniredis starts encore-miniredis-server. It picks its own port and
// prints PORT=<n> once it listens.
func runMiniredis(extraConfig string) (*ephemeral, string) {
	c := exec.Command(miniredisExecutable, "-")
	stdin, err := c.StdinPipe()
	if err != nil {
		panic(err)
	}
	stdout, err := c.StdoutPipe()
	if err != nil {
		panic(err)
	}

	if err := c.Start(); err != nil {
		panic(fmt.Sprintf("starting %s: %s", miniredisExecutable, err))
	}

	// The server reads its config until stdin closes.
	fmt.Fprintf(stdin, "port 0\nbind 127.0.0.1\nappendonly no\n%s", extraConfig)
	stdin.Close()

	scanner := bufio.NewScanner(stdout)
	if !scanner.Scan() {
		c.Process.Kill()
		c.Wait()
		panic(fmt.Sprintf("%s: no readiness line on stdout", miniredisExecutable))
	}
	line := scanner.Text()
	if !strings.HasPrefix(line, "PORT=") {
		c.Process.Kill()
		c.Wait()
		panic(fmt.Sprintf("%s: unexpected output: %q", miniredisExecutable, line))
	}
	addr := fmt.Sprintf("127.0.0.1:%s", strings.TrimPrefix(line, "PORT="))

	e := ephemeral(*c)
	return &e, addr
}

func (e *ephemeral) Close() {
	((*exec.Cmd)(e)).Process.Kill()
	((*exec.Cmd)(e)).Wait()
}

// arbitraryPort returns a port nothing listens on.
func arbitraryPort() int {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	defer l.Close()
	_, port, err := net.SplitHostPort(l.Addr().String())
	if err != nil {
		panic(err)
	}
	p, err := strconv.Atoi(port)
	if err != nil {
		panic(err)
	}
	return p
}
