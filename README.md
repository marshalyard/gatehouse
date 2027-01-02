# gatehouse

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

The API gateway: it gives a function a public address. Its
[design](https://marshalyard.github.io/docs/design/gatehouse.html) says where it is going.

**So far (steps 1 to 13, without TLS):** routes from a config file, an OpenAPI document or signalbox, open to anyone, to
whom stationmaster's policies let, to whom a function of the tenant lets, to users of an application, or to programs
with a key. A function gets each request as an event, as
it does from pointsman, and a route can also answer at once and leave the rest to pointsman.

## Use

```sh
gatehouse check config.yaml     # shows what is open to whom
gatehouse run config.yaml       # SIGHUP reads the routes again
curl -H 'host: shop.example' http://127.0.0.1:8040/orders/42
```

Every setting is in [gatehouse.example.yaml](gatehouse.example.yaml).

- **`access` has to be written** for each route: `public` and `function` are open to anyone (`function` says that the
  function checks), and `stationmaster` needs `gatehouse:CallRoute` on `gatehouse:<tenant>:route/<name>`.
- **Many routes at once** come from an OpenAPI document: see [below](#from-an-openapi-document).
- **For a webhook,** a route can take `event` in place of `to`: see [below](#answered-later).
- **For text that a function writes as it goes,** there is `stream: true`: see [below](#bit-by-bit).
- **For a page that wants to know at once,** there is `channel` in place of `to`: see [below](#events-to-the-browser).
- **For pages that many ask for,** there is `cache: { max: 5m }`: see [below](#a-cache).
- **An authorizer** decides instead, with `access: { authorizer: { function: check-session } }`: see below.
- **Users of an application** are let in by their tokens, with `access: { jwt: { issuer: …, audience: … } }`: see below.
- **Programs of others** are let in by a key that the tenant gave them, with `access: key`: see [below](#api-keys).
- **Rates:** by default a client may ask a route 20 times a second, and all together 200 times. A client is an IPv4
  address, or the first 64 bits of an IPv6 one. Behind a proxy that is not in `server.behind`, everyone is one client.
- **`allow_from`** limits a route to addresses, and **`cors`** says which pages of other addresses may use it;
  gatehouse then answers the browser's `OPTIONS` itself, without starting the function.
- **For a proxy that gets certificates on demand,** `server.manage` answers `/hosts?domain=…` with `200` for a name
  that is served.
- **No TLS:** put a proxy such as Caddy in front before anyone outside reaches it, and name its network in
  `server.behind`.
- **A route** takes a host of its tenant, a path that is exact or ends in `/*`, and methods. The function gets the
  whole path.

## From an OpenAPI document

```yaml
tenants:
  shop:
    apis:
      catalog:
        host: shop.example
        path: /catalog                       # in front of the document's paths; none if left out
        spec: /etc/gatehouse/catalog.yaml    # read again on SIGHUP
        publish: /openapi.json               # /catalog/openapi.json; left out, it is not given to anyone
```

```yaml
openapi: 3.1.0
info: { title: Catalog, version: "1" }
paths:
  /items/{id}:
    get:
      operationId: getItem
      x-marshalyard: { function: catalog-read, access: public }
      parameters:
        - { name: id, in: path, required: true, schema: { type: string, pattern: "^[a-z0-9]{8}$" } }
```

- **Each operation is a route** named `<api>.<operationId>`, such as `catalog.getItem`. `x-marshalyard` takes
  `function`, `access`, `timeout`, `rate`, `concurrency`, `cors`, `stream` and `cache`; at the top of the document all but `access`, for
  every operation.
- **Checked:** parameters in the path, query and headers, that a required body is there, its type, and a JSON body
  against its `schema`. Answers are not checked.
- **In a schema:** `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `minProperties`,
  `maxProperties`, `items`, `prefixItems`, `minItems`, `maxItems`, `uniqueItems`, `minLength`, `maxLength`,
  `pattern`, `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, `allOf`, `anyOf`, `oneOf`,
  `not` and `$ref` into the document. Other keywords are refused. `format` checks nothing.
- **In a parameter** the type is a single value or a list of them, and cookie parameters and styles other than the
  default ones are refused.
- **A body with a schema** (`application/json` or `…+json`, the only types that may have one) is read whole, checked,
  and passed on as the client sent it. It may not be compressed, no name may be twice in an object, and it may be
  nested 64 deep. Checking has a largest amount of work.
- **One tenant does not use up what others have:** each has 16 MiB of the 64 MiB for bodies being checked, and a
  document whose schemas would take too much memory is refused.
- **An API owns what is below its `path`:** what the document does not have is `404` or `405`, and a `/*` route above
  it does not take it.
- `gatehouse check` lists the operations, and what in a document only describes.

## With stationmaster

Add its address and key. gatehouse prints its own public key when it starts, which an operator registers:

```yaml
kind: Component
name: gatehouse
component: gatehouse
key: "b71c…"
```

roundhouse is then called in the name of the route, so a route may call its own function without a policy. A caller
sends its token in `Marshalyard-Token`, made with `stationmaster token --for gatehouse`, and the function reads who
they are in `ce-caller`. With `logbook`, each refusal is a line about its route, with the answer's trace ID; at most
60 a minute for a route.

## Answered later

```yaml
pointsman:
  url: http://pointsman:8080
tenants:
  shop:
    routes:
      new-order:
        host: shop.example
        path: /webhooks/orders/*
        event:
          type: order.received
          keep_headers: { X-GitHub-Event: githubevent }   # at most 16; each becomes an attribute
        access: public
```

The client gets `202` and `{"id":"…"}` once pointsman has stored the event. What subscribes to `order.received` runs then,
with retries.

- **The function gets the body** as it came, with its `content-type`, and what else is an attribute: `ce-subject` is the
  path below the route, and `keep_headers` names headers. Other headers, the method and the query are not kept.
- **Only `POST`,** unless `methods` says more.
- **`Idempotency-Key`** becomes the event's ID. pointsman still takes the event each time, so the function has to look at it.
- **A client cannot write the event itself:** its `ce-*` headers are removed, and a body of the type
  `application/cloudevents` gets `415`. Who may send real events has an account, and uses pointsman.
- **`Authorization` and `Cookie` cannot be kept,** as pointsman writes events to its disk. An authorizer can look at them.
- **`502`** if nothing subscribes to the event: it would be lost. The log says so.
- **The largest body** is the smaller of `server.max_request_size` and pointsman's `server.max_event_size`, which is
  64 KiB unless set.
- **An API's operation cannot do this yet.**

## With signalbox

With a `signalbox` section, hosts, routes, APIs and keys come from signalbox while gatehouse runs, and `hosts` and `tenants`
in the file are an error. `domain` and `defaults` stay in the file.

```yaml
signalbox:
  url: http://signalbox:8050
  public_key: "9f2a…"            # signalbox prints it when it starts
```

- **Each item is taken or refused alone.** What is refused stays as it was, and signalbox is told why.
- **An API's document is first read by a process of its own,** which gets five seconds, 256 MiB of memory and nothing
  of gatehouse's environment. A document that needs more, or crashes it, is refused, and nobody else waits for it.
- **A route needs a host that its tenant has.** `<label>.<domain>` can only be the tenant's of that name.
- **Until gatehouse knows what is served,** it answers `503` and `/readyz` says why. Later it starts from the copy in
  `storage`, also without signalbox.

## With an authorizer

```yaml
access:
  authorizer:
    function: check-session     # of the same tenant
    identity: [authorization]   # headers that say who calls; a request without one gets 401 at once
    keep: 30s                   # default 0: asked every time; at most 5m, and needs `identity`
    timeout: 5s                 # the default
```

The function gets the request's headers, method and path, without its body, as an event of the type `http.authorize`.
With `2xx` the request goes on, `401` and `403` refuse it, and anything else gives `503`. It may answer with
`Gatehouse-User` and `Gatehouse-Context` (4 KiB together), which the target function reads as `ce-user` and
`ce-context`, with `ce-userissuer` saying which authorizer said so.

A kept answer is used for the same route, method, path, query and `identity` headers, so set `keep` only if nothing
else decides: a session that was ended works until the time is over. Only a change of the authorizer's settings or a
restart forgets answers earlier, and not a reload for something else. Asking has its own
rate and number at once, as large as the route's `rate.all` and `concurrency`, and is counted in
`gatehouse_authorizer_calls_total`.

## Users of an application

```yaml
access:
  jwt:
    issuer: https://login.example     # any OpenID Connect provider, exactly as in the token's `iss`
    audience: shop-api                # has to be in `aud`
    scopes: [orders.write]            # all of them, in `scope` or `scp`
    require: { groups: [admins] }     # each claim has one of these values, alone or in a list
```

The token comes in `Authorization: Bearer`. The function reads its `sub` as `ce-user`, and the issuer as `ce-userissuer`. It
gets the token too, if it wants to know more.

- **Checked:** the signature (`RS256` from 2048 bits, `ES256` or `EdDSA`), `iss`, `aud`, `exp`, `nbf` and `sub`. Clocks may differ by
  a minute. The issuer's key decides the algorithm, and nothing in a token says where a key is.
- **Answers:** `401` without a valid token, `403` if a scope or a claim is missing, `503` if the issuer's keys could not be
  fetched yet. `WWW-Authenticate` says what is asked for, and the route's log says why.
- **Keys** are fetched for the first token, and again in the background after ten minutes. A token with an unknown key makes
  gatehouse look again, at most once a minute. If the issuer is away, known keys go on. Each tenant has its own copy.
- **A user who signs out** keeps access until the token ends, as gatehouse does not ask the issuer. So tokens should be short.
- **The issuer has to be on the public internet, with TLS.** An operator can allow others with `server.allow_internal`, such as
  `['http://login:8080']`. A change of that needs a restart.

## API keys

```yaml
tenants:
  shop:
    keys:
      acme:
        sha256: 5d41…       # of the key; gatehouse never has the key itself
        rate: 1000/h        # of all its requests, on any route; no limit of its own if left out
    routes:
      partner: { host: shop.example, path: /partner/*, to: partner-api, access: key }
```

Any key of the tenant opens any of its routes with `access: key`. A program sends it in `X-Api-Key`, and the function
reads its name, here `acme`, in `ce-apikey`. The header itself goes no further. An event gets the name too.

- **Make a key** of at least 32 random bytes, such as with `openssl rand -hex 32`, and its hash, which is what
  `printf %s "$KEY" | shasum -a 256` prints first. One that a person thought of can be guessed from its hash.
- **To change a key,** add one with another name, give it to the program, and remove the old one once nobody uses it. It counts at
  once, and what is running then goes on to its end.
- **Answers:** `401` without one key that is known, and `429` with `Retry-After` past the key's rate.
- **Not for browsers:** everyone who sees the page has the key. So it goes with neither `channel` nor `cache`.

## Bodies

A request takes its place among those of its route, its tenant and all (`concurrency`, `server.max_concurrency`) once its
body is there. So a slow upload keeps nobody from a function, and the route's `timeout` begins after it.

- **Time:** a body may take 30 seconds, with no pause longer than 10.
- **At once:** one client may be sending 32 to a tenant. All clients of a tenant may be sending `server.max_concurrency`.
- **Memory:** bodies are held until they are answered, in 4 MiB for each client of a tenant, 16 MiB for each tenant
  and 64 MiB in all. A body waits until there is room for all of it.

A client is an IPv4 address, or the first 64 bits of an IPv6 one. Behind a proxy that is not in `server.behind`, all clients
are one.

## Bit by bit

An answer is held until the function has ended well, so a client never gets a `200` from a function that then fails. With
`stream: true` the client gets status and headers as soon as the function has set them, and the body as it is written: for
server-sent events, text from a language model, or a large download. roundhouse has to be 0.24 or later.

- **Something can still go wrong after the status.** The connection is then closed without the end that HTTP has, which a
  client notices, and the log says why.
- **Time:** the route's `timeout` is for the start. Then there may be 60 seconds without anything, so write a comment line now
  and then, and 15 minutes in all. The function's own `timeout`, in roundhouse, is for the whole call and has to be raised.
- **Size:** 100 MiB. Other answers may have 10 MiB.
- **At once:** 32 requests of a tenant to routes that stream, besides the other limits. A stream keeps its place until it ends.
- A client that reads slowly slows the function down.
- If gatehouse stops, streams end early. A browser's `EventSource` connects again by itself.

## Events to the browser

```yaml
news: { host: shop.example, path: /news, channel: all, access: public }
mine: { host: shop.example, path: /mine, channel: own, access: { authorizer: { function: check-session, identity: [cookie] } } }
```

Whoever asks for such a route gets [server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html) for as long
as they stay, and no function runs for it. What is sent to the route comes from pointsman, by a subscription in signalbox with
`to: { channel: mine }`. An event becomes `id`, `event`, which is its type, and `data`.

```js
function listen() {
  const events = new EventSource("/mine");
  events.onopen = readState;                                   // what was missed while nobody listened
  events.addEventListener("order.shipped", (e) => show(JSON.parse(e.data)));
  events.onerror = () => {                                     // a refusal is not tried again by itself
    if (events.readyState === EventSource.CLOSED) setTimeout(listen, 5000);
  };
}
```

- **`own`** gives a user only events whose subject is that user, as the `jwt` or the authorizer says. Nothing that a client writes
  changes that. An event without a subject is refused. **`all`** gives every event to everyone whom `access` lets in.
- **`EventSource` sends cookies and no `Authorization`.** So use an authorizer that reads the cookie, or read the answer of
  `fetch`, which can send a token.
- **Nothing is stored.** Who is not connected misses an event, so read the state first, and again after each `open`. One event can
  come twice, with the same `id`.
- **It ends after 15 minutes,** and the browser connects again by itself. So whoever may no longer listen stops hearing after that at
  the latest. A change of the route ends it at once.
- **Limits:** 64 KiB for an event, which has to be text; 10 listeners for each client, 250 for each tenant and 500 in all. One for
  whom more than 128 KiB wait is disconnected, and holds up nobody.
- **Who may send:** pointsman, for a destination of the same tenant, and whom a policy allows `gatehouse:SendToChannel` on
  `gatehouse:<tenant>:route/<name>`. They `POST` a CloudEvent to `/tenants/<tenant>/channels/<name>` of `server.manage`. This needs
  stationmaster.
- `gatehouse_events_passed_total` counts, and `gatehouse_requests_running` says how many listen.

## A cache

```yaml
page: { host: shop.example, path: /page, to: page, access: public, cache: { max: 5m, vary: [accept-language] } }
```

An answer is given again, without the function, for as long as the function says with `Cache-Control: max-age=60`, or `s-maxage`,
and at most for `max`. Without that nothing is kept. Only routes that anyone may call can have a cache.

- **On such a route the function gets no header of the client, but for those in `vary`,** nor the client's address. What
  could change the answer is in the key of the cache, or does not arrive, so nobody can have a wrong answer kept for others. The key
  is the route, `http` or `https`, the host, the path, the whole query, and the headers in `vary`.
- **A request with `Authorization`, `Cookie` or a body** is passed on as it is, and its answer is not kept.
- **Not kept either:** an answer with `Set-Cookie`, `private`, `no-store`, `no-cache` or `Vary: *`, one over 1 MiB, and every status but 200,
  204, 301, 308, 404 and 410.
- **One asks for all:** if many want an answer that is not there, one request goes to the function and the others wait.
- **Forgotten** is what was kept of an address once another method than `GET`, `HEAD` or `OPTIONS` succeeded there, all of a
  function once signalbox says that there is a new version, and everything if the config file is read again.
- **Memory:** 16 MiB for each tenant and 64 MiB in all. What was not used for longest goes first.
- `If-None-Match` gets `304`. What a client says with `Cache-Control` changes nothing, or anyone could have the function called.
- `Cache-Status` says what happened: `gatehouse; hit; ttl=42`, or `fwd=` and why the function was asked: `miss`, `bypass` or `method`.
  `gatehouse_cached_total` counts for each route, and `gatehouse_cache_bytes` is what the cache takes.

## What a client gets

Every answer has `Gatehouse-Trace`, the ID of the request's trace. One that is gatehouse's own, and not the
function's, has `Gatehouse-Refused` too:

| Status | `Gatehouse-Refused` | |
|---|---|---|
| 400 | `invalid` | not what the API's document says (the text names the parameter or the place in the body, never a value), no single `Host`, or a path that could be read in two ways: `.`, `..`, `//`, `\`, or an encoded slash, letter or digit |
| 401, 403 | `not-allowed` | no valid token, no policy allows it, the authorizer says no, a user's token lacks something, or not an address in `allow_from` |
| 404 | `no-route` | no such host or path |
| 405 | `method` | the path's routes take other methods |
| 408 | `slow` | the body took too long |
| 413 | `too-large` | the body is too large |
| 415 | `media-type` | the API's operation does not take a body of this type, or a compressed one; or a CloudEvent was sent to a route with `event` |
| 502 | `failed` | roundhouse or pointsman refused the request, or the function's answer could not be passed on |
| 429 | `rate` | too many requests; `Retry-After` says when |
| 503 | `busy`, `unavailable` | too many requests or bodies at once; roundhouse or pointsman cannot be reached; no permissions were received yet; the authorizer failed; or an issuer's keys are not known yet |
| 504 | `timeout` | the route's `timeout` passed |

## Operation

`server.manage` answers `/healthz`, `/readyz`, `/metrics` and `/hosts`. Publish only `server.listen`.

`SIGHUP` reads the config and the documents again. Requests in progress are not cut off.

- **A mistake in one route or API** leaves that one as it was, and everything else changes. If it was not there before,
  also after a restart, its path answers `503`, and its requests fall to no other route.
- **Two of a tenant that fit the same requests** leave all of that tenant as it was.
- **A mistake elsewhere,** such as in `server` or `hosts`, a field that does not exist, or a file that is not YAML,
  changes nothing at all, and gatehouse does not start with it.
- `gatehouse_reloads_total` counts reloads by `result`: `whole`, `partly` or `refused`. The log says what was wrong,
  and `gatehouse check` refuses any mistake.
- A change of the addresses, `server.allow_internal`, `stationmaster`, `signalbox`, `storage`, `logbook` or `tracing` needs a restart.

## Development

`cargo test` runs it all, with stand-ins for roundhouse, stationmaster and signalbox. `tests/image.sh` checks the container image.

## Licence

MIT or Apache-2.0.
