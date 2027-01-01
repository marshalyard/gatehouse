# gatehouse

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

The API gateway: it gives a function a public address. Its
[design](https://marshalyard.github.io/docs/design/gatehouse.html) says where it is going.

**So far (step 1):** routes that are open to anyone, from a config file. A function gets each request as an event,
as it does from pointsman.

## Use

```sh
gatehouse check config.yaml     # shows what is open to whom
gatehouse run config.yaml       # SIGHUP reads the routes again
curl -H 'host: shop.example' http://127.0.0.1:8040/orders/42
```

Every setting is in [gatehouse.example.yaml](gatehouse.example.yaml).

- **Only open routes:** `access: public` has to be written. Calls by accounts of stationmaster come in step 2. Until
  then roundhouse has to accept gatehouse without one: with no `stationmaster` of its own, and its token if it has one.
- **No TLS:** put a proxy such as Caddy in front before anyone outside reaches it, and name its network in
  `server.behind`.
- **A route** takes a host of its tenant, a path that is exact or ends in `/*`, and methods. The function gets the
  whole path.

## What a client gets

Every answer has `Gatehouse-Trace`, the ID of the request's trace. One that is gatehouse's own, and not the
function's, has `Gatehouse-Refused` too:

| Status | `Gatehouse-Refused` | |
|---|---|---|
| 400 | `invalid` | no single `Host`, or a path that could be read in two ways |
| 404 | `no-route` | no such host or path |
| 405 | `method` | the path's routes take other methods |
| 408 | `slow` | the body took too long |
| 413 | `too-large` | the body is too large |
| 502 | `failed` | roundhouse refused the call, or the function's answer could not be passed on |
| 503 | `busy`, `unavailable` | too many requests at once, or roundhouse cannot be reached |
| 504 | `timeout` | the route's `timeout` passed |

## Operation

`server.manage` answers `/healthz`, `/readyz` and `/metrics`. Publish only `server.listen`.

## Development

`cargo test` runs it all, with a stand-in for roundhouse. `tests/image.sh` checks the container image.

## Licence

MIT or Apache-2.0.
