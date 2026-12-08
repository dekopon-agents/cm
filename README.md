# cm

`cm` is the command line of the cm API: every command is one call on a client generated at build
time from the API's OpenAPI document, vendored as [`openapi/cm-api.json`](openapi/cm-api.json), so
a route the two sides disagree on does not compile, and an answer with a key the document does not
give is an error naming it. `cm --help` lists the commands. The API's address is `CM_API`; tokens
are minted locally from an Ed25519 key (`cm key new`, `cm token mint`, `cm token renew`) and read
on every call from `<CM_TOKEN_DIR or ~/.config/cm/tokens>/<epoch>/<name>.jwt`. `cm upgrade` puts
the release the API asks for in place of this binary, after checking its sha256 file.

The 0.19 line, which wrote campaign folders on disk, stays at the tag `cm-0.19.0` and its release.
`main` merges through a merge queue.
