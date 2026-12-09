package apitest_test

import (
	"context"
	"errors"
	"fmt"
	"io"
	"slices"
	"strings"
	"testing"
	"testing/synctest"

	"framework.encore.dev/v2/api"
	"framework.encore.dev/v2/api/apitest"
)

type Service struct{}

type Post struct {
	Text string `json:"text"`
	Kept string `json:"-"`
}

type Message struct {
	From, Text string
}

func (*Service) Chat(ctx context.Context, from string, stream *api.StreamInOut[Post, Message]) error {
	for post, err := range stream.All() {
		if err != nil {
			return err
		}
		if err := stream.Send(Message{from, post.Text + post.Kept}); err != nil {
			return err
		}
	}
	return nil
}

func (*Service) Sum(ctx context.Context, stream *api.StreamIn[int]) (int, error) {
	sum := 0
	for {
		n, err := stream.Recv()
		if err == io.EOF {
			return sum, nil
		} else if err != nil {
			return 0, err
		}
		sum += n
	}
}

func (*Service) Count(ctx context.Context, to int, stream *api.StreamOut[int]) error {
	for i := range to {
		if err := stream.Send(i + 1); err != nil {
			return err
		}
	}
	return nil
}

func collect[T any](t *testing.T, stream interface{ Recv() (T, error) }) []T {
	t.Helper()
	var out []T
	for {
		v, err := stream.Recv()
		if err == io.EOF {
			return out
		} else if err != nil {
			t.Fatal(err)
		}
		out = append(out, v)
	}
}

func ExampleStreamInOut() {
	stream, client := apitest.StreamInOut[Post, Message]()
	done := make(chan error, 1)
	go func() { done <- (&Service{}).Chat(context.Background(), "ada", stream) }()

	_ = client.Send(Post{Text: "hi"})
	msg, err := client.Recv()
	fmt.Println(msg.From, msg.Text, err)

	_ = client.Close()
	fmt.Println(<-done)
	// Output:
	// ada hi <nil>
	// <nil>
}

func ExampleStreamOut() {
	stream, client := apitest.StreamOut[int]()
	err := (&Service{}).Count(context.Background(), 2, stream)
	_ = stream.Close()
	fmt.Println(err)
	for n, err := range client.All() {
		fmt.Println(n, err)
	}
	// Output:
	// <nil>
	// 1 <nil>
	// 2 <nil>
}

func TestStreamIn(t *testing.T) {
	stream, client := apitest.StreamIn[int]()
	for n := range 1000 {
		if err := client.Send(n); err != nil {
			t.Fatal(err)
		}
	}
	_ = client.Close()
	// What was sent before the close is received.
	sum, err := (&Service{}).Sum(t.Context(), stream)
	if sum != 999*1000/2 || err != nil {
		t.Errorf("%d, %v", sum, err)
	}
	if err := client.Send(1); !errors.Is(err, api.ErrStreamClosed) {
		t.Errorf("sent once closed: %v", err)
	}
}

func TestStreamOut(t *testing.T) {
	stream, client := apitest.StreamOut[int]()
	if err := (&Service{}).Count(t.Context(), 3, stream); err != nil {
		t.Fatal(err)
	}
	_ = stream.Close()
	if got := collect(t, client); !slices.Equal(got, []int{1, 2, 3}) {
		t.Errorf("received %v", got)
	}
}

func TestAStreamEndsWithItsClient(t *testing.T) {
	stream, client := apitest.StreamInOut[Post, Message]()
	_ = client.Close()
	if _, err := stream.Recv(); err != io.EOF {
		t.Errorf("received %v", err)
	}
	if err := stream.Send(Message{}); !errors.Is(err, api.ErrStreamClosed) {
		t.Errorf("sent %v", err)
	}
}

func TestAnEndpointCanRunBesideItsClient(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		stream, client := apitest.StreamInOut[Post, Message]()
		done := make(chan error, 1)
		go func() {
			defer stream.Close()
			done <- (&Service{}).Chat(t.Context(), "ada", stream)
		}()
		// It waits for a message, which the test can tell.
		synctest.Wait()
		for _, text := range []string{"a", "b"} {
			// A message is what its JSON is.
			if err := client.Send(Post{Text: text, Kept: "!"}); err != nil {
				t.Fatal(err)
			}
			if got, err := client.Recv(); got != (Message{"ada", text}) || err != nil {
				t.Errorf("received %v, %v", got, err)
			}
		}
		_ = client.Close()
		if err := <-done; err != nil {
			t.Error(err)
		}
	})
}

type oneWay struct{}

func (oneWay) MarshalJSON() ([]byte, error)  { return []byte(`{}`), nil }
func (*oneWay) UnmarshalJSON(b []byte) error { return errors.New("no") }

func TestAMessageThatCannotBeDecodedIsTold(t *testing.T) {
	stream, client := apitest.StreamIn[oneWay]()
	if err := client.Send(oneWay{}); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if got := fmt.Sprint(recover()); !strings.Contains(got, "cannot be decoded") {
			t.Error(got)
		}
	}()
	_, _ = stream.Recv()
}

func TestAStreamOfNoTestHasNoClient(t *testing.T) {
	defer func() {
		if got := fmt.Sprint(recover()); !strings.Contains(got, "package apitest") {
			t.Error(got)
		}
	}()
	_, _ = new(api.StreamIn[int]).Recv()
}
