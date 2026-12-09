// Route tables and the paths the gateway router registers for each, which its
// tests `include!`.
//
// Each case is `(endpoints, paths)`: the endpoints' paths in Encore syntax
// (`:param`, `*wildcard`), then the sorted paths registered for them, in
// `matchit` 0.8 syntax with parameters named by position.
&[
    (&["/foo"], &["/foo", "/foo/"]),
    (&["/users/:id"], &["/users/{p0}", "/users/{p0}/"]),
    (&["/files/*rest"], &["/files/", "/files/{*rest}"]),
    (&["/"], &["/"]),
    (&["/foo", "/foo/"], &["/foo", "/foo/"]),
    (&["/foo", "/foo/*rest"], &["/foo", "/foo/", "/foo/{*rest}"]),
    (
        &["/users/:id", "/users/:userId/posts/:post"],
        &[
            "/users/{p0}",
            "/users/{p0}/",
            "/users/{p0}/posts/{p1}",
            "/users/{p0}/posts/{p1}/",
        ],
    ),
]
