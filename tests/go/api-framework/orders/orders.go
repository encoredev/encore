// Command orders serves the orders service, declaring its endpoints via
// api.Service and calling the users service's private endpoints and streams.
package main

import (
	"context"
	"fmt"
	"log"
	"sync"

	"framework.encore.dev/v2/api"
	encore "sdk.encore.dev/v2"
	"sdk.encore.dev/v2/clients"

	"apiframework/orders/encore_gen/clients/usersapi"
)

// Service keeps orders in memory.
type Service struct {
	mu     sync.Mutex
	orders []*Order
}

func newService() *Service {
	return &Service{orders: []*Order{}}
}

func (s *Service) health() health { return health{} }

var healthGroup = api.Group[health]{
	Routes: api.Routes[health]{
		"GET /healthz": {Handle: api.Void(health.Healthz)},
	},
}

// API declares the orders service's HTTP endpoints.
var API = api.Service[*Service]{
	Expose: []string{"api"},
	Routes: api.Routes[*Service]{
		"POST /orders":          {Handle: api.Handler((*Service).Place)},
		"GET /orders":           {Handle: api.NoReq((*Service).List)},
		"GET /orders/customers": {Handle: api.NoReq((*Service).Customers)},
		"GET /orders/streams":   {Handle: api.NoReq((*Service).Streams)},
	},
	Groups: api.Groups[*Service]{
		"/orders": api.Sub((*Service).health, healthGroup),
	},
}

func main() {
	if err := encore.Run(API.Bind(newService())); err != nil {
		log.Fatal(err)
	}
}

// Order is an order of an item.
type Order struct {
	ID   int    `json:"id"`
	Item string `json:"item"`
}

type PlaceParams struct {
	Item string `json:"item"`
}

// Place places an order.
func (s *Service) Place(ctx context.Context, p *PlaceParams) (*Order, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	o := &Order{ID: len(s.orders) + 1, Item: p.Item}
	s.orders = append(s.orders, o)
	return o, nil
}

type ListResponse struct {
	Orders []*Order `json:"orders"`
}

// List lists the orders placed.
func (s *Service) List(ctx context.Context) (*ListResponse, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return &ListResponse{Orders: s.orders}, nil
}

type CustomersResponse struct {
	Customers int `json:"customers"`
}

// Customers says how many users there are to take orders from, asking the
// users service's private Count endpoint with its generated client.
func (s *Service) Customers(ctx context.Context) (*CustomersResponse, error) {
	count, err := usersapi.Count(ctx, nil)
	if err != nil {
		return nil, err
	}
	return &CustomersResponse{Customers: int(count.Users)}, nil
}

type StreamsResponse struct {
	Chat      []string `json:"chat"`
	Sum       int64    `json:"sum"`
	Countdown []int64  `json:"countdown"`
	Refused   string   `json:"refused"`
}

// Streams calls each of the users service's streams with its client.
func (s *Service) Streams(ctx context.Context) (*StreamsResponse, error) {
	// A stream lasts as long as its context.
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	resp := &StreamsResponse{}

	name, token := "ada", "t"
	chat, err := usersapi.Chat(ctx, &usersapi.ChatInput{Room: "go", Name: &name, XToken: &token})
	if err != nil {
		return nil, err
	}
	for _, text := range []string{"hi", "bye"} {
		if err := chat.Send(usersapi.ChatPost{Text: text}); err != nil {
			return nil, err
		}
		msg, err := chat.Recv()
		if err != nil {
			return nil, err
		}
		resp.Chat = append(resp.Chat, fmt.Sprintf("%s: %s", msg.From, msg.Text))
	}
	if err := chat.Close(); err != nil {
		return nil, err
	}

	sum, err := usersapi.Sum(ctx, nil)
	if err != nil {
		return nil, err
	}
	for _, n := range []int64{40, 2, 0} {
		if err := sum.Send(n); err != nil {
			return nil, err
		}
	}
	total, err := sum.Response()
	if err != nil {
		return nil, err
	}
	resp.Sum = total.Total

	from := int64(3)
	countdown, err := usersapi.Countdown(ctx, &usersapi.CountdownInput{From: &from})
	if err != nil {
		return nil, err
	}
	for n, err := range countdown.All() {
		if err != nil {
			return nil, err
		}
		resp.Countdown = append(resp.Countdown, n)
	}

	// The error Chat fails with, which closes the stream.
	refused, err := usersapi.Chat(ctx, &usersapi.ChatInput{Room: "go"})
	if err != nil {
		return nil, err
	}
	if _, err := refused.Recv(); clients.Code(err) != clients.Unauthenticated {
		return nil, fmt.Errorf("refused with %w", err)
	} else {
		resp.Refused = err.Error()
	}
	return resp, nil
}

// health is an unexported value-receiver group composed via api.Sub.
type health struct{}

func (health) Healthz(ctx context.Context) error { return nil }
