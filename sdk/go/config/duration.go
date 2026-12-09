package config

import (
	"encoding/json/v2"
	"fmt"
	"regexp"
	"time"
)

// Duration represents a non-negative duration in a config file, written as a
// string such as "30s", "250ms", or "1h30m". Values consist of one or more
// unsigned numbers each followed by a unit (ns, us, µs, ms, s, m, or h).
//
// Duration embeds time.Duration and adds JSON string marshaling, because
// encoding/json/v2 does not define a default format for time.Duration.
type Duration struct {
	time.Duration
}

// durationPattern matches valid Duration strings, matching the schema pattern
// in encore_appconfig (DURATION_PATTERN) so runtime validation and Go parsing
// agree. Unlike time.ParseDuration, signed values and bare "0" are rejected.
var durationPattern = regexp.MustCompile(`^([0-9]+(\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$`)

// ParseDuration parses a config duration string such as "30s" or "1h30m".
func ParseDuration(s string) (Duration, error) {
	if !durationPattern.MatchString(s) {
		return Duration{}, fmt.Errorf("%q is not a duration: write one like \"30s\", \"250ms\" or \"1h30m\"", s)
	}
	d, err := time.ParseDuration(s)
	if err != nil {
		return Duration{}, fmt.Errorf("%q is not a duration: %w", s, err)
	}
	return Duration{d}, nil
}

// UnmarshalJSON decodes a [Duration] from a JSON string.
func (d *Duration) UnmarshalJSON(data []byte) error {
	var s string
	if err := json.Unmarshal(data, &s); err != nil {
		return fmt.Errorf("a duration is a string, like \"30s\"")
	}
	parsed, err := ParseDuration(s)
	if err != nil {
		return err
	}
	*d = parsed
	return nil
}

// MarshalJSON encodes d as a JSON string using time.Duration.String.
func (d Duration) MarshalJSON() ([]byte, error) {
	return json.Marshal(d.Duration.String())
}
