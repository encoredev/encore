package redis

import (
	"context"
	"errors"
	"iter"
	"strings"
)

// The scans, on both forms that run commands. Written out rather than
// generated with the groups' commands: they return an iteration, not a reply.
//
// As with Redis's own SCAN, an element present for the whole iteration is
// returned at least once — possibly more — and one added or removed during it
// may or may not be.

// Scan iterates over keys in the database.
//
//	for key, err := range Sessions.Generic.Scan(ctx, redis.ScanOptions{Pattern: "user:*"}) {
//		if err != nil {
//			return err
//		}
//		...
//	}
func (c GenericCommands) Scan(ctx context.Context, options ScanOptions) iter.Seq2[string, error] {
	return scanKeys(ctx, c.t, options)
}

// Scan iterates over keys in the database. See [GenericCommands.Scan].
func (c GenericReadCommands) Scan(ctx context.Context, options ScanOptions) iter.Seq2[string, error] {
	return scanKeys(ctx, c.t, options)
}

// Hscan iterates over field-value pairs in the hash stored at key.
func (c HashCommands) Hscan(ctx context.Context, key string, options ScanOptions) iter.Seq2[FieldValue, error] {
	return scanFields(ctx, c.t, key, options)
}

// Hscan iterates over field-value pairs in the hash stored at key.
func (c HashReadCommands) Hscan(ctx context.Context, key string, options ScanOptions) iter.Seq2[FieldValue, error] {
	return scanFields(ctx, c.t, key, options)
}

// Sscan iterates over members of the set stored at key.
func (c SetCommands) Sscan(ctx context.Context, key string, options ScanOptions) iter.Seq2[string, error] {
	return scanMembers(ctx, c.t, key, options)
}

// Sscan iterates over members of the set stored at key.
func (c SetReadCommands) Sscan(ctx context.Context, key string, options ScanOptions) iter.Seq2[string, error] {
	return scanMembers(ctx, c.t, key, options)
}

// Zscan iterates over members and scores of the sorted set stored at key.
func (c SortedSetCommands) Zscan(ctx context.Context, key string, options ScanOptions) iter.Seq2[ScoredMember, error] {
	return scanScored(ctx, c.t, key, options)
}

// Zscan iterates over members and scores of the sorted set stored at key.
func (c SortedSetReadCommands) Zscan(ctx context.Context, key string, options ScanOptions) iter.Seq2[ScoredMember, error] {
	return scanScored(ctx, c.t, key, options)
}

func scanKeys(ctx context.Context, t target, options ScanOptions) iter.Seq2[string, error] {
	return func(yield func(string, error) bool) {
		_, prefix, err := t.open(ctx)
		if err != nil {
			yield("", err)
			return
		}
		// Keys are scanned across the whole server, so the pattern has to
		// select this database's: its prefix, then what was asked for.
		pattern := options.Pattern
		if prefix != "" {
			if pattern == "" {
				pattern = "*"
			}
			pattern = escapeGlob(prefix) + pattern
		}
		for batch, err := range scanBatches(ctx, t, cmd("scan", "SCAN", false), pattern, options.Count) {
			if err != nil {
				yield("", err)
				return
			}
			for _, item := range batch {
				key, err := text(item)
				if !yield(strings.TrimPrefix(key, prefix), err) || err != nil {
					return
				}
			}
		}
	}
}

func scanMembers(ctx context.Context, t target, key string, options ScanOptions) iter.Seq2[string, error] {
	return func(yield func(string, error) bool) {
		for batch, err := range scanBatches(ctx, t, cmd("sscan", "SSCAN", false).key(key), options.Pattern, options.Count) {
			if err != nil {
				yield("", err)
				return
			}
			for _, item := range batch {
				member, err := text(item)
				if !yield(member, err) || err != nil {
					return
				}
			}
		}
	}
}

func scanFields(ctx context.Context, t target, key string, options ScanOptions) iter.Seq2[FieldValue, error] {
	return func(yield func(FieldValue, error) bool) {
		for batch, err := range scanBatches(ctx, t, cmd("hscan", "HSCAN", false).key(key), options.Pattern, options.Count) {
			if err == nil && len(batch)%2 != 0 {
				err = errors.New("redis: HSCAN reply has an odd number of elements")
			}
			if err != nil {
				yield(FieldValue{}, err)
				return
			}
			for i := 0; i < len(batch); i += 2 {
				field, err := text(batch[i])
				var value string
				if err == nil {
					value, err = text(batch[i+1])
				}
				if !yield(FieldValue{Field: field, Value: value}, err) || err != nil {
					return
				}
			}
		}
	}
}

func scanScored(ctx context.Context, t target, key string, options ScanOptions) iter.Seq2[ScoredMember, error] {
	return func(yield func(ScoredMember, error) bool) {
		for batch, err := range scanBatches(ctx, t, cmd("zscan", "ZSCAN", false).key(key), options.Pattern, options.Count) {
			var members []ScoredMember
			if err == nil {
				members, err = scoredMembers(batch)
			}
			if err != nil {
				yield(ScoredMember{}, err)
				return
			}
			for _, m := range members {
				if !yield(m, nil) {
					return
				}
			}
		}
	}
}

// scanBatches runs base — a scan command, up to its cursor — from cursor 0
// until the server says there is no more, yielding each batch it returns.
func scanBatches(ctx context.Context, t target, base *command, pattern string, count int64) iter.Seq2[[]any, error] {
	return func(yield func([]any, error) bool) {
		cursor := "0"
		for {
			c := &command{operation: base.operation, name: base.name, args: append([]cmdArg(nil), base.args...)}
			c.arg(cursor)
			if pattern != "" {
				c.arg("MATCH").arg(pattern)
			}
			if count > 0 {
				c.arg("COUNT").arg(count)
			}
			parts, err := t.run(ctx, c).array()
			if err == nil && len(parts) != 2 {
				err = errors.New("redis: invalid SCAN reply: expected cursor and batch")
			}
			var batch []any
			if err == nil {
				if cursor, err = text(parts[0]); err == nil {
					batch, err = arrayOf(parts[1])
				}
			}
			if err != nil {
				// An iteration that failed is over: asking again would repeat
				// the request that failed.
				yield(nil, err)
				return
			}
			if !yield(batch, nil) || cursor == "0" {
				return
			}
		}
	}
}

// escapeGlob is text with the characters a glob pattern gives meaning to
// escaped.
func escapeGlob(text string) string {
	var b strings.Builder
	for _, c := range text {
		switch c {
		case '*', '?', '[', ']', '\\':
			b.WriteByte('\\')
		}
		b.WriteRune(c)
	}
	return b.String()
}
