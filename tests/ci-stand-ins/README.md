# Stand-ins for the sibling libraries

`Cargo.toml` uses three libraries from `../../libs`, which are not in this repository. CI copies these stand-ins there, so
that it can build the server and run its unit tests. They contain only the names that the server uses.
The functions do nothing, and the NATS subjects are made-up values, so no test here checks the real ones.

They are for tests only. A release build needs the real libraries.
