package sqldb

import (
	"context"
	"net"
	"os"
	"strings"
	"testing"
	"time"
	_ "unsafe" // for go:linkname

	"github.com/jackc/pgx/v5"

	"encore.dev/appruntime/exported/config"
)

func TestDBConf(t *testing.T) {
	// Unset all the "PG*" variables that may affect the test.
	for _, env := range os.Environ() {
		key, _, _ := strings.Cut(env, "=")
		if strings.HasPrefix(key, "PG") {
			_ = os.Unsetenv(key)
		}
	}

	tests := []struct {
		Srv      *config.SQLServer
		DB       *config.SQLDatabase
		Host     string
		Port     uint16
		MaxConns uint32
	}{
		{
			Srv: &config.SQLServer{
				Host: "/cloudsql/foo",
			},
			DB: &config.SQLDatabase{
				EncoreName:     "ignore",
				DatabaseName:   "dbname",
				User:           "user",
				Password:       "password",
				MaxConnections: 10,
			},
			Host:     "/cloudsql/foo",
			Port:     5432,
			MaxConns: 10,
		},
		{
			Srv: &config.SQLServer{
				Host: "test:123",
			},
			DB: &config.SQLDatabase{
				EncoreName:     "ignore",
				DatabaseName:   "dbname",
				User:           "user",
				Password:       "password",
				MaxConnections: 0,
			},
			Host:     "test",
			Port:     123,
			MaxConns: 30,
		},
		{
			Srv: &config.SQLServer{
				Host: "hostname",
			},
			DB: &config.SQLDatabase{
				EncoreName:     "ignore",
				DatabaseName:   "dbname",
				User:           "user",
				Password:       "password",
				MaxConnections: 100,
			},
			Host:     "hostname",
			Port:     5432,
			MaxConns: 100,
		},
	}

	for i, test := range tests {
		cfg, err := dbConf(test.Srv, test.DB, "")
		if err != nil {
			t.Fatalf("test %d: unexpected error: %v", i, err)
		}

		if cfg.ConnConfig.Host != test.Host {
			t.Fatalf("test %d: got host %s, want %q", i, cfg.ConnConfig.Host, test.Host)
		} else if cfg.ConnConfig.Port != test.Port {
			t.Fatalf("test %d: got port %d, want %d", i, cfg.ConnConfig.Port, test.Port)
		} else if cfg.ConnConfig.Database != test.DB.DatabaseName {
			t.Fatalf("test %d: got db %s, want %q", i, cfg.ConnConfig.Database, test.DB.DatabaseName)
		} else if cfg.ConnConfig.User != test.DB.User {
			t.Fatalf("test %d: got user %s, want %q", i, cfg.ConnConfig.User, test.DB.User)
		} else if cfg.ConnConfig.Password != test.DB.Password {
			t.Fatalf("test %d: got password %s, want %q", i, cfg.ConnConfig.Password, test.DB.Password)
		} else if cfg.MaxConnLifetime != time.Hour {
			t.Fatalf("test %d: got max conn lifetime %v, want %v", i, cfg.MaxConnLifetime, time.Hour)
		} else if cfg.MaxConnLifetimeJitter != 10*time.Minute {
			t.Fatalf("test %d: got max conn lifetime jitter %v, want %v", i, cfg.MaxConnLifetimeJitter, 10*time.Minute)
		}
	}
}

// Apps open connections of their own from the pool config's ConnString, so it
// has to carry the password, quoted so that any password survives the trip.
func TestDBConfConnStringCarriesPassword(t *testing.T) {
	unsetPGEnv(t)

	passwords := []string{
		"password",
		`with space`,
		`it's`,
		`back\slash`,
		`'quoted'`,
		`a=b dbname=other`,
		`!#$^&*()-_=+[]{}|;:,.<>?/` + "`~",
	}
	for _, pw := range passwords {
		cfg, err := dbConf(&config.SQLServer{Host: "test:123"}, &config.SQLDatabase{
			DatabaseName: "dbname",
			User:         "user",
			Password:     pw,
		}, "")
		if err != nil {
			t.Fatalf("password %q: unexpected error: %v", pw, err)
		}
		if cfg.ConnConfig.Password != pw {
			t.Errorf("password %q: config has password %q", pw, cfg.ConnConfig.Password)
		}

		reparsed, err := pgx.ParseConfig(cfg.ConnString())
		if err != nil {
			t.Fatalf("password %q: parse ConnString: %v", pw, err)
		}
		if reparsed.Password != pw {
			t.Errorf("password %q: ConnString has password %q", pw, reparsed.Password)
		}
		if reparsed.Database != "dbname" {
			t.Errorf("password %q: ConnString has database %q", pw, reparsed.Database)
		}
	}
}

// An empty password is left out rather than written as "password= dbname=x",
// which would be parsed as the password "dbname=x".
func TestDBConfEmptyPassword(t *testing.T) {
	unsetPGEnv(t)

	cfg, err := dbConf(&config.SQLServer{Host: "test:123"}, &config.SQLDatabase{
		DatabaseName: "dbname",
		User:         "user",
	}, "")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if cfg.ConnConfig.Password != "" {
		t.Errorf("got password %q, want none", cfg.ConnConfig.Password)
	}
	if cfg.ConnConfig.Database != "dbname" {
		t.Errorf("got database %q, want %q", cfg.ConnConfig.Database, "dbname")
	}
}

// unsetPGEnv unsets the "PG*" variables that may affect a test for its duration.
func unsetPGEnv(t *testing.T) {
	for _, env := range os.Environ() {
		key, _, _ := strings.Cut(env, "=")
		if strings.HasPrefix(key, "PG") {
			t.Setenv(key, "")
			_ = os.Unsetenv(key)
		}
	}
}

// A server without socket settings keeps the dialer the pool would otherwise
// use, so the common case is unchanged.
func TestDBConfSocketSettingsAreOptional(t *testing.T) {
	unsetPGEnv(t)

	cfg, err := dbConf(&config.SQLServer{Host: "test:123"}, &config.SQLDatabase{
		DatabaseName: "dbname",
		User:         "user",
	}, "")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if cfg.ConnConfig.DialFunc == nil {
		t.Fatal("no dialer at all")
	}
}

// The socket settings have to reach the dialer the pool opens connections
// with, or a lost reply keeps a query waiting for the kernel's own timeouts.
// What a platform does with them is covered by the platform's own test.
func TestDBConfUsesSocketSettings(t *testing.T) {
	unsetPGEnv(t)

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	defer ln.Close()

	cfg, err := dbConf(&config.SQLServer{
		Host:               "test:123",
		TCPUserTimeout:     30 * time.Second,
		KeepalivesIdle:     30 * time.Second,
		KeepalivesInterval: 10 * time.Second,
		KeepalivesRetries:  3,
		ConnectTimeout:     10 * time.Second,
	}, &config.SQLDatabase{
		DatabaseName: "dbname",
		User:         "user",
	}, "")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	conn, err := cfg.ConnConfig.DialFunc(context.Background(), "tcp", ln.Addr().String())
	if err != nil {
		t.Fatalf("dial through the pool's dialer: %v", err)
	}
	_ = conn.Close()
}

func TestNewDialer(t *testing.T) {
	if d := newDialer(&config.SQLServer{Host: "test:123"}); d != nil {
		t.Fatalf("got a dialer for a server without socket settings: %+v", d)
	}

	d := newDialer(&config.SQLServer{
		Host:               "test:123",
		TCPUserTimeout:     30 * time.Second,
		KeepalivesIdle:     30 * time.Second,
		KeepalivesInterval: 10 * time.Second,
		KeepalivesRetries:  3,
		ConnectTimeout:     10 * time.Second,
	})
	if d == nil {
		t.Fatal("got no dialer for a server with socket settings")
	}
	if d.Timeout != 10*time.Second {
		t.Errorf("connect timeout is %v, want %v", d.Timeout, 10*time.Second)
	}
	want := net.KeepAliveConfig{
		Enable:   true,
		Idle:     30 * time.Second,
		Interval: 10 * time.Second,
		Count:    3,
	}
	if d.KeepAliveConfig != want {
		t.Errorf("keepalive config is %+v, want %+v", d.KeepAliveConfig, want)
	}
	if d.Control == nil {
		t.Error("no control function, so TCP_USER_TIMEOUT is never set")
	}

	// Only keepalive settings still produce a dialer, without a connect
	// timeout or TCP_USER_TIMEOUT.
	d = newDialer(&config.SQLServer{Host: "test:123", KeepalivesIdle: 30 * time.Second})
	if d == nil {
		t.Fatal("got no dialer for a server with keepalive settings")
	}
	if d.Timeout != 0 {
		t.Errorf("connect timeout is %v, want none", d.Timeout)
	}
	if d.Control != nil {
		t.Error("got a control function without TCP_USER_TIMEOUT configured")
	}
	if d.KeepAliveConfig.Idle != 30*time.Second {
		t.Errorf("keepalive idle is %v, want %v", d.KeepAliveConfig.Idle, 30*time.Second)
	}
}
