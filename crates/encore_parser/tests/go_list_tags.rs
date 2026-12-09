//! The packages found through the module graph are `go list -deps`'s with
//! build tags set through `GOFLAGS`, which pick other files of a package
//! (`purego`, `netgo`): a test binary of its own, as it sets `GOFLAGS` for
//! the whole process. Skipped without `go`.

mod go_deps;
use go_deps::{compare_with_go_list, go_ready, hello_world};

#[test]
fn packages_found_through_the_module_graph_with_goflags_tags_are_go_lists() {
    // SAFETY: set before anything here reads the environment, and only in this
    // binary's one test.
    unsafe {
        std::env::set_var("GOFLAGS", "-tags=netgo,osusergo,purego");
    }
    if !go_ready() {
        return;
    }
    compare_with_go_list(&[hello_world()]);
}
