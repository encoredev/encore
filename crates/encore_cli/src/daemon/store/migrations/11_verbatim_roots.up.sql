-- On Windows, the daemon of v2.0.0-beta.9 and before recorded each checkout's
-- root and repository as the OS canonicalized them, verbatim: \\?\C:\....
-- Since then a path is canonicalized to C:\... wherever that names the same
-- place, so a checkout recorded verbatim was not found where it is, and was
-- registered as a new app with none of its data. Its row is made one whose
-- repository has not been looked at, as a row an older daemon left is: the
-- registry then finds it under the root it has now, and moves it there.
UPDATE workspace SET repo = NULL
WHERE substr(root, 1, 4) = '\\?\' OR substr(repo, 1, 4) = '\\?\';
