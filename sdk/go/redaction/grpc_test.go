package redaction_test

import (
	"bytes"
	"fmt"
	"net/http"
	"testing"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protodesc"
	"google.golang.org/protobuf/types/descriptorpb"
	"sdk.encore.dev/v2/redaction"
)

func TestGRPCDescriptorSelectsPolicyAndStreamingDirection(t *testing.T) {
	for _, client := range []bool{false, true} {
		for _, server := range []bool{false, true} {
			t.Run(fmt.Sprintf("client=%t/server=%t", client, server), func(t *testing.T) {
				file, err := protodesc.NewFile(&descriptorpb.FileDescriptorProto{
					Name: proto.String("probe.proto"), Package: proto.String("probe"), Syntax: proto.String("proto3"),
					MessageType: []*descriptorpb.DescriptorProto{{Name: proto.String("Message"), Field: []*descriptorpb.FieldDescriptorProto{
						{Name: proto.String("secret"), Number: proto.Int32(1), Type: descriptorpb.FieldDescriptorProto_TYPE_STRING.Enum()},
						{Name: proto.String("label"), Number: proto.Int32(2), Type: descriptorpb.FieldDescriptorProto_TYPE_STRING.Enum()},
					}}},
					Service: []*descriptorpb.ServiceDescriptorProto{{Name: proto.String("Check"), Method: []*descriptorpb.MethodDescriptorProto{{
						Name: proto.String("Run"), InputType: proto.String(".probe.Message"), OutputType: proto.String(".probe.Message"),
						ClientStreaming: proto.Bool(client), ServerStreaming: proto.Bool(server),
					}}}},
				}, nil)
				if err != nil {
					t.Fatal(err)
				}
				rpc := redaction.New().GRPC(file.Services().Get(0).Methods().Get(0))
				metadata := http.Header{"X-Other": {"one", "two"}}
				trailers := http.Header{"X-Trailer": {"ok"}}
				for _, message := range [][]byte{nil, {}} {
					request, err := rpc.Request(redaction.GRPCInput{Metadata: metadata, Message: message})
					if err != nil {
						t.Fatal(err)
					}
					if (request.Message == nil) != (message == nil) || len(request.Metadata.Values("X-Other")) != 2 {
						t.Fatalf("request: %+v", request)
					}
					response, err := rpc.Response(redaction.GRPCResponseInput{Metadata: metadata, Message: message, Trailers: trailers})
					if err != nil {
						t.Fatal(err)
					}
					if (response.Message == nil) != (message == nil) || len(response.Metadata.Values("X-Other")) != 2 || response.Trailers.Get("X-Trailer") != "ok" {
						t.Fatalf("response: %+v", response)
					}
					response.Metadata.Set("X-Other", "changed")
					response.Trailers.Set("X-Trailer", "changed")
					if metadata.Get("X-Other") != "one" || trailers.Get("X-Trailer") != "ok" {
						t.Fatal("original metadata changed")
					}
				}
				original := []byte("\x0a\x03raw\x12\x02ok")
				for _, direction := range []struct {
					name      string
					message   func() (*redaction.Payload, error)
					streaming bool
				}{
					{"request", func() (*redaction.Payload, error) {
						out, err := rpc.Request(redaction.GRPCInput{Message: original})
						return out.Message, err
					}, client}, {"response", func() (*redaction.Payload, error) {
						out, err := rpc.Response(redaction.GRPCResponseInput{Message: original})
						return out.Message, err
					}, server},
				} {
					t.Run(direction.name, func(t *testing.T) {
						result, err := direction.message()
						if err != nil {
							t.Fatal(err)
						}
						if result == nil {
							t.Fatal("missing captured message")
						}
						if direction.streaming {
							if result.Kind != redaction.Withheld || result.Reason != "streaming" || result.Body != nil {
								t.Fatalf("streaming result: %+v", result)
							}
						} else if result.Kind != redaction.Recorded || !bytes.Equal(result.Body, []byte("\x0a\x0a[REDACTED]\x12\x02ok")) || result.Truncated {
							t.Fatalf("unary result: %+v", result)
						}
						if !bytes.Equal(original, []byte("\x0a\x03raw\x12\x02ok")) {
							t.Fatal("original changed")
						}
					})
				}
			})
		}
	}
}
