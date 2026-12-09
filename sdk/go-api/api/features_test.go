package api

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"

	"framework.encore.dev/v2/errs"
	"sdk.encore.dev/v2/clients"
)

// --- status codes, cookies, body limits, wildcards and header names ---

type FeatureService struct{}

type Created struct {
	ID     string `json:"id"`
	Status int    `encore:"httpstatus"`
}

func (FeatureService) Create(ctx context.Context) (*Created, error) {
	return &Created{ID: "c1", Status: http.StatusCreated}, nil
}

type Plain struct {
	ID     string `json:"id"`
	Status int    `encore:"httpstatus"`
}

// Zero leaves the status 200.
func (FeatureService) Plain(ctx context.Context) (*Plain, error) {
	return &Plain{ID: "p"}, nil
}

type Login struct {
	Session *http.Cookie `cookie:"session"`
	Theme   string       `cookie:"theme"`
	Empty   string       `cookie:"empty"`
	Name    string       `json:"name"`
}

func (FeatureService) Login(ctx context.Context) (*Login, error) {
	return &Login{
		Session: &http.Cookie{Value: "s3cr3t", HttpOnly: true, Secure: true, Path: "/", MaxAge: 3600, SameSite: http.SameSiteStrictMode},
		Theme:   "dark",
		Name:    "grace",
	}, nil
}

type Upload struct {
	Data string `json:"data"`
}

func (FeatureService) Upload(ctx context.Context, u *Upload) (*Upload, error) { return u, nil }

type FileParams struct {
	Rest string `path:"rest"`
}

type FileResponse struct {
	Rest string `json:"rest"`
}

func (FeatureService) File(ctx context.Context, p *FileParams) (*FileResponse, error) {
	return &FileResponse{Rest: p.Rest}, nil
}

var featureAPI = Service[FeatureService]{
	Routes: Routes[FeatureService]{
		"POST /create":       {Handle: NoReq(FeatureService.Create)},
		"GET /plain":         {Handle: NoReq(FeatureService.Plain)},
		"POST /login":        {Handle: NoReq(FeatureService.Login)},
		"POST /upload":       {BodyLimit: 16, Handle: Handler(FeatureService.Upload)},
		"GET /files/{*rest}": {Handle: Handler(FeatureService.File)},
	},
}

func TestAStatusCodeFieldSetsTheStatus(t *testing.T) {
	s := featureAPI.Bind(FeatureService{})
	w := do(t, s, httptest.NewRequest("POST", "/create", nil))
	if w.Code != http.StatusCreated {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	// Not in the body.
	if got := strings.TrimSpace(w.Body.String()); got != `{"id":"c1"}` {
		t.Errorf("body %s", got)
	}
	w = do(t, s, httptest.NewRequest("GET", "/plain", nil))
	if w.Code != http.StatusOK {
		t.Errorf("a zero status code: %d", w.Code)
	}
}

func TestCookieFieldsSetCookiesWithTheirOptions(t *testing.T) {
	s := featureAPI.Bind(FeatureService{})
	w := do(t, s, httptest.NewRequest("POST", "/login", nil))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	cookies := w.Result().Cookies()
	byName := map[string]*http.Cookie{}
	for _, c := range cookies {
		byName[c.Name] = c
	}
	session := byName["session"]
	if session == nil || session.Value != "s3cr3t" || !session.HttpOnly || !session.Secure || session.MaxAge != 3600 || session.SameSite != http.SameSiteStrictMode {
		t.Errorf("session cookie %+v", session)
	}
	if theme := byName["theme"]; theme == nil || theme.Value != "dark" {
		t.Errorf("theme cookie %+v", theme)
	}
	if _, ok := byName["empty"]; ok {
		t.Errorf("an empty value set a cookie")
	}
	if got := strings.TrimSpace(w.Body.String()); got != `{"name":"grace"}` {
		t.Errorf("body %s", got)
	}
}

func TestABodyOverItsLimitIsRefused(t *testing.T) {
	s := featureAPI.Bind(FeatureService{})
	w := do(t, s, httptest.NewRequest("POST", "/upload", strings.NewReader(`{"data":"ok"}`)))
	if w.Code != 200 {
		t.Fatalf("within the limit: status %d: %s", w.Code, w.Body)
	}
	over := `{"data":"` + strings.Repeat("x", 64) + `"}`
	w = do(t, s, httptest.NewRequest("POST", "/upload", strings.NewReader(over)))
	if w.Code != 413 {
		t.Fatalf("over the limit: status %d: %s", w.Code, w.Body)
	}
	e := decodeJSON[errBody](t, w)
	if e.Code != "invalid_argument" || !strings.Contains(e.Message, "limit of 16 bytes") {
		t.Errorf("error %+v", e)
	}
	// A body that is not a strings.Reader has no length.
	w = do(t, s, httptest.NewRequest("POST", "/upload", io.MultiReader(strings.NewReader(over))))
	if w.Code != 413 {
		t.Fatalf("over the limit, without a length: status %d: %s", w.Code, w.Body)
	}
}

// sink reads the whole body of a raw request and answers with how much it
// read, or 499 with how much when the read failed on the body's limit.
func sink(w http.ResponseWriter, r *http.Request) {
	n, err := io.Copy(io.Discard, r.Body)
	if maxErr := (*http.MaxBytesError)(nil); errors.As(err, &maxErr) {
		w.WriteHeader(499)
	} else if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	fmt.Fprint(w, n)
}

func TestARawBodyOverItsLimitIsRefused(t *testing.T) {
	s := Stateless{
		Routes: StatelessRoutes{
			"/default":   {Handle: FuncRaw(sink)},
			"/raised":    {BodyLimit: 4 * MiB, Handle: FuncRaw(sink)},
			"/lowered":   {BodyLimit: 16, Handle: FuncRaw(sink)},
			"/unlimited": {BodyLimit: NoBodyLimit, Handle: FuncRaw(sink)},
		},
		Groups: StatelessGroups{
			"/g": {BodyLimit: KiB, Routes: StatelessRoutes{"/sink": {Handle: FuncRaw(sink)}}},
		},
	}.Bind()
	limited := Stateless{BodyLimit: 32, Routes: StatelessRoutes{"/sink": {Handle: FuncRaw(sink)}}}.Bind()

	for _, c := range []struct {
		name   string
		srv    http.Handler
		path   string
		size   int64
		status int
	}{
		{"under the default", s, "/default", DefaultBodyLimit, 200},
		{"over the default", s, "/default", DefaultBodyLimit + 1, 413},
		{"under a raised limit", s, "/raised", 3 * MiB, 200},
		{"over a raised limit", s, "/raised", 4*MiB + 1, 413},
		{"under a lowered limit", s, "/lowered", 16, 200},
		{"over a lowered limit", s, "/lowered", 17, 413},
		{"without a limit", s, "/unlimited", 8 * MiB, 200},
		{"under a group's limit", s, "/g/sink", KiB, 200},
		{"over a group's limit", s, "/g/sink", KiB + 1, 413},
		{"under a service's limit", limited, "/sink", 32, 200},
		{"over a service's limit", limited, "/sink", 33, 413},
	} {
		t.Run(c.name, func(t *testing.T) {
			w := do(t, c.srv, httptest.NewRequest("POST", c.path, strings.NewReader(strings.Repeat("x", int(c.size)))))
			if w.Code != c.status {
				t.Fatalf("status %d, want %d: %.100s", w.Code, c.status, w.Body)
			}
			if c.status == 200 {
				if got := w.Body.String(); got != fmt.Sprint(c.size) {
					t.Errorf("the handler read %s bytes, want %d", got, c.size)
				}
				return
			}
			e := decodeJSON[errBody](t, w)
			if e.Code != "invalid_argument" || !strings.Contains(e.Message, fmt.Sprintf("limit of %d bytes", c.size-1)) {
				t.Errorf("error %+v", e)
			}
		})
	}

	t.Run("without a length", func(t *testing.T) {
		for _, c := range []struct {
			size   int
			status int
		}{{16, 200}, {17, 499}} {
			// A body that is not a strings.Reader has no length.
			r := httptest.NewRequest("POST", "/lowered", io.MultiReader(strings.NewReader(strings.Repeat("x", c.size))))
			if r.ContentLength != -1 {
				t.Fatalf("ContentLength %d", r.ContentLength)
			}
			w := do(t, s, r)
			if w.Code != c.status {
				t.Errorf("%d bytes: status %d, want %d: %s", c.size, w.Code, c.status, w.Body)
			}
		}
	})
}

func TestMiddlewareReadsNoMoreOfABodyThanItsLimit(t *testing.T) {
	read := make(chan error, 1)
	s := Stateless{
		BodyLimit: 16,
		Use: []Middleware{func(next http.Handler) http.Handler {
			return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				_, err := io.ReadAll(r.Body)
				read <- err
				next.ServeHTTP(w, r)
			})
		}},
		Routes: StatelessRoutes{"/sink": {Handle: FuncRaw(sink)}},
	}.Bind()
	// Without a length, so the endpoint cannot refuse it before middleware reads it.
	do(t, s, httptest.NewRequest("POST", "/sink", io.MultiReader(strings.NewReader(strings.Repeat("x", int(MiB))))))
	if err := <-read; !errors.As(err, new(*http.MaxBytesError)) {
		t.Errorf("the middleware's read: %v", err)
	}
}

func TestAStreamHasNoBodyLimit(t *testing.T) {
	srv := Stateless{
		BodyLimit: 16,
		Routes: StatelessRoutes{
			"/echo": {Handle: FuncStreamInOut(func(ctx context.Context, s *StreamInOut[string, string]) error {
				v, err := s.Recv()
				if err != nil {
					return err
				}
				return s.Send(v)
			})},
		},
	}.Bind()
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	text := `"` + strings.Repeat("x", 1024) + `"`
	ws := dial(t, ts.URL+"/echo", nil)
	write(t, ws, websocket.MessageText, text)
	expect(t, ws, text, "closed 1000 ")
}

func TestAWildcardTakesTheRestOfThePath(t *testing.T) {
	s := featureAPI.Bind(FeatureService{})
	w := do(t, s, httptest.NewRequest("GET", "/files/a/b/c.txt", nil))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if got := decodeJSON[map[string]any](t, w)["rest"]; got != "a/b/c.txt" {
		t.Errorf("rest %v", got)
	}
}

// --- errors that are not *errs.Error but say what went wrong ---

// sqlStateErr is a database error, as the Infra SDK's *postgres.Error is.
type sqlStateErr string

func (e sqlStateErr) Error() string    { return "ERROR: duplicate key (SQLSTATE " + string(e) + ")" }
func (e sqlStateErr) SQLState() string { return string(e) }

type DBService struct{}

func (DBService) Missing(ctx context.Context) error {
	return fmt.Errorf("user 42: %w", sql.ErrNoRows)
}

func (DBService) Duplicate(ctx context.Context) error { return sqlStateErr("23505") }

func TestDatabaseErrorsAnswerWithTheirCode(t *testing.T) {
	s := Service[DBService]{
		Routes: Routes[DBService]{
			"GET /missing":    {Handle: Void(DBService.Missing)},
			"POST /duplicate": {Handle: Void(DBService.Duplicate)},
		},
	}.Bind(DBService{})
	for _, tc := range []struct {
		req    *http.Request
		status int
		code   string
	}{
		{httptest.NewRequest("GET", "/missing", nil), 404, "not_found"},
		{httptest.NewRequest("POST", "/duplicate", nil), 409, "already_exists"},
	} {
		w := do(t, s, tc.req)
		if w.Code != tc.status {
			t.Errorf("%s: status %d: %s", tc.req.URL.Path, w.Code, w.Body)
			continue
		}
		if e := decodeJSON[errBody](t, w); e.Code != tc.code {
			t.Errorf("%s: error %+v", tc.req.URL.Path, e)
		}
	}
}

type CallingService struct{}

func (CallingService) Answered(ctx context.Context) error {
	return fmt.Errorf("getting the product: %w", clients.NewCallError(clients.NotFound, "no such product"))
}

func (CallingService) NoAnswer(ctx context.Context) error {
	return &clients.CallError{Code: clients.Unavailable, Message: "GET http://10.0.0.7:8080/products: connection refused", Err: errors.New("refused")}
}

func (CallingService) TimedOut(ctx context.Context) error {
	return &clients.CallError{Code: clients.DeadlineExceeded, Message: "the call ran past its deadline", Err: context.DeadlineExceeded}
}

func TestAFailedCallIsInternal(t *testing.T) {
	s := Service[CallingService]{
		Routes: Routes[CallingService]{
			"GET /answered":  {Handle: Void(CallingService.Answered)},
			"GET /no-answer": {Handle: Void(CallingService.NoAnswer)},
			"GET /timed-out": {Handle: Void(CallingService.TimedOut)},
		},
	}.Bind(CallingService{})
	for _, tc := range []struct {
		path    string
		status  int
		code    string
		message string
	}{
		// The other service's code is not the endpoint's to answer with.
		{"/answered", 500, "internal", "an internal error occurred"},
		{"/no-answer", 500, "internal", "an internal error occurred"},
		// The call's own deadline is the context's error.
		{"/timed-out", 504, "deadline_exceeded", "deadline exceeded"},
	} {
		w := do(t, s, httptest.NewRequest("GET", tc.path, nil))
		if w.Code != tc.status {
			t.Errorf("%s: status %d: %s", tc.path, w.Code, w.Body)
			continue
		}
		if e := decodeJSON[errBody](t, w); e.Code != tc.code || e.Message != tc.message {
			t.Errorf("%s: error %+v", tc.path, e)
		}
	}
}

type EncoreHeaderParams struct {
	Trace string `header:"X-Encore-Trace"`
}

type EncoreHeaderService struct{}

func (EncoreHeaderService) Do(ctx context.Context, p *EncoreHeaderParams) error { return nil }

type BadStatus struct {
	Status string `encore:"httpstatus"`
}

type BadStatusService struct{}

func (BadStatusService) Do(ctx context.Context) (*BadStatus, error) { return nil, nil }

func TestWhatBindRefuses(t *testing.T) {
	for _, tc := range []struct {
		name string
		bind func()
		want string
	}{
		{
			name: "encore header",
			bind: func() {
				Service[EncoreHeaderService]{
					Routes: Routes[EncoreHeaderService]{
						"POST /do": {Handle: NoResp(EncoreHeaderService.Do)},
					},
				}.Bind(EncoreHeaderService{})
			},
			want: "headers named X-Encore-… are Encore's own",
		},
		{
			name: "bad status",
			bind: func() {
				Service[BadStatusService]{
					Routes: Routes[BadStatusService]{
						"POST /do": {Handle: NoReq(BadStatusService.Do)},
					},
				}.Bind(BadStatusService{})
			},
			want: "must be an integer of at least 16 bits",
		},
	} {
		msg := panicked(tc.bind)
		if !strings.Contains(msg, tc.want) {
			t.Errorf("%s: panic %q, want %q", tc.name, msg, tc.want)
		}
	}
}

var _ = time.Second

// --- review fixes: cookies, location fields in the body, status, messages ---

type CookieCases struct {
	Zero   http.Cookie  `cookie:"zero"`
	Nil    *http.Cookie `cookie:"nil"`
	Delete http.Cookie  `cookie:"gone"`
}

type BadStatusWithCookie struct {
	Session string `cookie:"session"`
	Trace   string `header:"X-Trace"`
	Status  int    `encore:"httpstatus"`
}

type LocatedInBody struct {
	Limit int    `header:"X-Limit"`
	Name  string `json:"name"`
}

type ReviewService struct{}

func (ReviewService) Cookies(ctx context.Context) (*CookieCases, error) {
	return &CookieCases{Delete: http.Cookie{MaxAge: -1}}, nil
}

func (ReviewService) BadStatus(ctx context.Context) (*BadStatusWithCookie, error) {
	return &BadStatusWithCookie{Session: "s3cr3t", Trace: "t", Status: 42}, nil
}

func (ReviewService) Located(ctx context.Context, p *LocatedInBody) (*LocatedInBody, error) {
	return &LocatedInBody{Name: fmt.Sprintf("%s:%d", p.Name, p.Limit)}, nil
}

func (ReviewService) Wrapped(ctx context.Context) error {
	return errs.Wrap(sqlStateErr("23505"), "could not add the user")
}

func (ReviewService) WrappedInText(ctx context.Context) error {
	return fmt.Errorf("dial postgres://guard:hunter2@10.0.0.5:5432: %w", errs.B().Code(errs.NotFound).Msg("no such order").Err())
}

func (ReviewService) Coded(ctx context.Context) error {
	return fmt.Errorf("inserting user@example.com: %w", sqlStateErr("23505"))
}

func reviewServer(t *testing.T) http.Handler {
	return Service[ReviewService]{
		Routes: Routes[ReviewService]{
			"GET /cookies":    {Handle: NoReq(ReviewService.Cookies)},
			"GET /bad-status": {Handle: NoReq(ReviewService.BadStatus)},
			"POST /located":   {Handle: Handler(ReviewService.Located)},
			"POST /wrapped":   {Handle: Void(ReviewService.Wrapped)},
			"POST /coded":     {Handle: Void(ReviewService.Coded)},
			"POST /in-text":   {Handle: Void(ReviewService.WrappedInText)},
		},
	}.Bind(ReviewService{})
}

func TestAnEmptyCookieSetsNothingButADeletionDoes(t *testing.T) {
	w := do(t, reviewServer(t), httptest.NewRequest("GET", "/cookies", nil))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	got := map[string]*http.Cookie{}
	for _, c := range w.Result().Cookies() {
		got[c.Name] = c
	}
	if _, ok := got["zero"]; ok {
		t.Error("the zero http.Cookie set a cookie")
	}
	if _, ok := got["nil"]; ok {
		t.Error("a nil cookie set a cookie")
	}
	if c := got["gone"]; c == nil || c.MaxAge >= 0 {
		t.Errorf("a deletion cookie: %+v", c)
	}
}

func TestAnInvalidStatusAnswersWithNothingOfTheResponse(t *testing.T) {
	w := do(t, reviewServer(t), httptest.NewRequest("GET", "/bad-status", nil))
	if w.Code != 500 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if len(w.Result().Cookies()) != 0 || w.Header().Get("X-Trace") != "" {
		t.Errorf("the failed response set %v, X-Trace %q", w.Result().Cookies(), w.Header().Get("X-Trace"))
	}
}

func TestTheBodyHoldsNothingOfAFieldThatTravelsElsewhere(t *testing.T) {
	req := httptest.NewRequest("POST", "/located", strings.NewReader(`{"name":"grace","Limit":"not a number"}`))
	req.Header.Set("X-Limit", "5")
	w := do(t, reviewServer(t), req)
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if got := decodeJSON[map[string]any](t, w)["name"]; got != "grace:5" {
		t.Errorf("name %v", got)
	}
}

func TestClientsAreToldOnlyTheMessagesOfErrs(t *testing.T) {
	s := reviewServer(t)
	w := do(t, s, httptest.NewRequest("POST", "/wrapped", nil))
	if e := decodeJSON[errBody](t, w); w.Code != 409 || e.Message != "could not add the user" {
		t.Errorf("wrapped: %d %+v", w.Code, e)
	}
	w = do(t, s, httptest.NewRequest("POST", "/in-text", nil))
	if e := decodeJSON[errBody](t, w); w.Code != 404 || e.Code != "not_found" || e.Message != "no such order" {
		t.Errorf("in text: %d %+v", w.Code, e)
	}
	w = do(t, s, httptest.NewRequest("POST", "/coded", nil))
	if e := decodeJSON[errBody](t, w); w.Code != 409 || e.Code != "already_exists" || e.Message != "already exists" {
		t.Errorf("coded: %d %+v", w.Code, e)
	}
}

// --- requests that validate themselves ---

type Orders struct{ placed int }

type Order struct {
	Quantity int    `json:"quantity"`
	Coupon   string `json:"coupon"`
}

func (o *Order) Validate() error {
	if o.Quantity <= 0 {
		return errors.New("the quantity must be positive")
	}
	if o.Coupon == "expired" {
		return &errs.Error{Code: errs.FailedPrecondition, Message: "the coupon has expired"}
	}
	return nil
}

func (s *Orders) Place(ctx context.Context, o *Order) error {
	s.placed++
	return nil
}

func TestARequestThatFailsItsValidationIsNotServed(t *testing.T) {
	orders := &Orders{}
	s := Service[*Orders]{
		Routes: Routes[*Orders]{
			"POST /orders": {Handle: NoResp((*Orders).Place)},
		},
	}.Bind(orders)
	for _, tc := range []struct {
		body, code, message string
		status              int
	}{
		{`{"quantity":0}`, "invalid_argument", "validation failed: the quantity must be positive", 400},
		{`{"quantity":1,"coupon":"expired"}`, "failed_precondition", "the coupon has expired", 400},
	} {
		w := do(t, s, httptest.NewRequest("POST", "/orders", strings.NewReader(tc.body)))
		if e := decodeJSON[errBody](t, w); w.Code != tc.status || e.Code != tc.code || e.Message != tc.message {
			t.Errorf("%s: %d %+v", tc.body, w.Code, e)
		}
	}
	if orders.placed != 0 {
		t.Fatalf("an invalid order was placed")
	}
	if w := do(t, s, httptest.NewRequest("POST", "/orders", strings.NewReader(`{"quantity":2}`))); w.Code != 200 || orders.placed != 1 {
		t.Errorf("a valid order: %d %s, placed %d", w.Code, w.Body, orders.placed)
	}
}
