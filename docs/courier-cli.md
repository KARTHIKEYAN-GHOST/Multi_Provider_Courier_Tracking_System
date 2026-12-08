# The `courier` command-line tool

There is no web application. The server has an HTTP API, and `courier` is the tool people use
with it. It is a single file at the top of the checkout (`./courier`). It needs Python 3.10 or
newer and the standard library only, so there is nothing to install. To use it from anywhere:
`sudo install -m 755 courier /usr/local/bin/courier`.

## Signing in

```
courier login        # asks for your API key (hidden), checks it, keeps it in ~/.config/courier/key
```

The key comes from `COURIER_API_KEY` or from that file, never from the command line, where
every user of the machine could see it (`ps`) and the shell's history would keep it. The tool
refuses a key file that others can read (`chmod 600 ~/.config/courier/key`) or one that is a
symbolic link.

`COURIER_URL` is the server, by default `http://127.0.0.1:8080`. It must be
`http(s)://host[:port]` and nothing more. Plain http to another machine is refused, because the
key would travel readable. `COURIER_ALLOW_HTTP=1` allows it anyway and prints a warning. A
redirect is never followed, so the key never goes to the place a redirect points to. Proxies
from the environment are not used.

## Tracking

```
courier track "Sky King" AB123456789
courier track sky king AB123456789 --ref "order 7"
courier track "Sky King" AB123456789 --extra
```

The last word is the tracking number and the words before it are the courier's name, in any
spelling ("SkyKing", "sky king" and "SKY-KING" are one courier). What happens:

- A name the system knows: the parcel is looked up.
- A name it nearly knows: it asks "Did you mean ...?" and lists the couriers. Pick one by its
  number, or `n` for "none of these: a new courier". Outside a terminal it prints them and
  exits with code 3.
- A name nobody knows: the courier is started. Its website is searched for, a platform admin
  approves it, and the system learns to read its tracking. Your lookup starts by itself once
  that is done. `courier list` shows where it stands.

`--extra` asks for anything else the courier gave you. Press Enter to skip a question. The API
key, token, password, client secret and account or customer code are typed hidden. Username,
client id, a link and other tracking numbers are typed visibly. Secret values go only into the
request to the server. There they are stored encrypted and **held**: they are not used, and
nothing is sent to any website, until a platform admin has approved the courier's website. Your
organization's own stored login is never replaced by them. Of a link, only the site itself
(`https://track.example.com/`) stays readable. A link with anything more (a path, a `?` or a
`#`) is kept whole as a secret too: share links carry short tokens in the path.

A key or password typed as the tracking number, the reference or the courier's name is refused
("this looks like a key or password ... give it as an extra") and stored nowhere. A link to a
paste site or a file-sharing host (pastebin, a Google Doc, Dropbox, a gist ...) is refused too.
A link to a site outside the courier's own waits for a platform admin (`approve-host`); the
lookup goes on without it.

A courier that needs a login your organization has not given (nor the platform) answers
`needs_login`. **The request is kept**: it starts by itself once the login is given. In a
terminal, `track` asks "Give it now? [y/N]" and runs `login-for`; otherwise it prints the
command:

```
Request 0193a1b2-... is kept. this courier needs a login, and your organization has none stored; ...
Give it later with: courier login-for 0193a1b2-...
```

## Giving a login for a request

```
courier login-for 0193a1b2       # an id or its first 6+ characters
```

It shows the request's stage and asks only for what the courier needs (the kinds the Engine
names: an API key, a token, a username, a password, a client id or secret, an account code).
Secret ones are typed hidden; a username and a client id visibly. Without named kinds it asks
for everything `--extra` asks for, except more tracking numbers. Values are never taken from the
command line. They are stored encrypted in your organization's scope, never another
organization's, and released at once where a platform admin approved the courier's site (or it
is your organization's own address). The answer prints "Stored encrypted." and the request's
new stage. A platform admin (no organization) is told to store the platform's login with
`courier-admin set-credential` instead: a typed secret never becomes everyone's login. At most
10 per request and day.

## Following your requests

```
courier list               # your requests: ID, COURIER, NUMBER, STAGE, LAST UPDATE
courier list --all         # an organization's admin: every request of the organization, with BY
courier show 0193a1b2      # one request (an id or its first 6+ characters) and its history
```

STAGE is one of:

| Stage | Meaning |
|---|---|
| `searching_site` | the courier's website is searched for |
| `waiting_site_approval` | a platform admin is to confirm its website, or your secrets wait for that |
| `building` | the system is learning to read the courier's tracking |
| `waiting_review` | the new reader waits for the owner's review |
| `deploying` | the new reader is being installed |
| `needs_login` | the courier needs a login: give it with `courier login-for <id>` (the kinds asked for are shown) |
| `needs_host` | the courier is reached on a host outside its site; a platform admin decides |
| `login_refused` | the courier refused the stored login |
| `site_not_found` | no website was found; try again with its link (`--extra`) |
| `failed` | the system could not learn to read the courier |
| `under_repair` | the reader is being repaired; lookups resume by themselves |
| `needs_person` | the courier asks a person for a code or a picture check |
| `looking_up` | a lookup is running |
| `tracked` | the parcel's status and last update |

## Challenges

```
courier challenges             # codes, picture checks or logins a courier asks a person for
courier answer <id>            # answer one
```

A picture is saved as `./challenge-<id>.png` (or `.jpg`, `.gif`, `.webp`), readable by you only.
An existing file is never overwritten. Fields marked secret are typed hidden.

## Approving a courier's website (platform admins)

```
courier approve skyking                     # shows the site, how it was found, then asks
courier approve "Sky King" --url https://www.skyking.example/track   # your own address instead
courier reject skyking --reason "a shop, not the courier"
```

The courier is named by its code or its name. Before you are asked, `approve` shows the site
found, how it was found (Wikidata, a web search, or a link a user gave), the official website,
the page title, and whether users gave secrets for it. A site that is already in use but was
never approved by a platform admin (an organization admin's address) is **confirmed** instead.
That releases the users' held secrets. `--yes` skips the question.

Approving also opens the site's registrable domain to the AI (`live.skyking.co` approved:
any host under `skyking.co`, for requests without secrets); on shared hosting or a public suffix
only the exact host, and the answer says so. A site Wikidata names as the courier's official
website may be approved automatically (docs/review1-phase1.md); it then shows "approved by:
auto", and secrets users give for it wait until you confirm it here.

The same endpoints are in the API: `GET /v1/discoveries`, and
`POST /v1/providers/{code}/discovery/approve`, `/reject` and `/confirm`. From the server's own
command line they are `admin list-discoveries`, `approve-site`, `reject-site` and
`confirm-site`.

## Hosts outside a courier's site (platform admins)

```
courier approve-host skyking docs.partnerapi.com            # read once as plain text (doc)
courier approve-host skyking api.partnerapi.com --as api    # one of the courier's hosts
courier reject-host skyking
```

A host waits when a user's link points outside the courier's site ("a user gave this link"), or
when the AI found the courier is reached on another domain ("the AI asked for this host"). Before
you are asked, the command shows the host, where it came from, and what it will receive: `doc`
(the default) is read by the AI once, as plain text, and is never sent a secret or used by the
adapter; `api` (only for a host the AI asked for) becomes one of the courier's hosts, which its
login may be sent to. Only the exact host that waits can be approved. `--yes` skips the
question. Rejecting a host the AI asked for fails the courier's build with a plain reason.

## The API underneath

`POST /v1/tracking-requests` takes `provider_name` (or `provider_code`), `tracking_number`, and
optionally `reference`, `new_courier` and `extras`. `extras` holds the fixed slots `api_key`,
`token`, `username`, `password`, `client_id`, `client_secret`, `account_code`, `link` and
`extra_tracking_numbers` (at most 5, each its own request). The answer adds `stage`, `message`,
`provider_name`, the names (never the values) in `secrets_held`, and `extra_requests`.
`GET /v1/tracking-requests?scope=organization` is an organization admin's view. An organization's
admin may also read a member's request, its events and its jobs, but cannot refresh or cancel
it.

A courier that needs a login nobody in the caller's scope gave answers `409 needs_login` with
`request_id`, `kinds` and `next` (`courier login-for <id>`); the request is kept.
`PUT /v1/tracking-requests/{id}/extras` takes the same `extras` slots (not
`extra_tracking_numbers`) for the caller's own active request (any other: 404) and answers `id`,
`stage`, `message`, `secrets_held` (names) and `released`. `POST
/v1/providers/{code}/hosts/approve` (`{"host", "as": "doc"|"api"}`) and `/hosts/reject` are
for platform admins; `GET /v1/discoveries` lists `pending_host`, `pending_host_source` and
`pending_host_note`.

Exit codes: 0 done (a request kept for a login too), 1 an error (the server's message), 2 wrong
usage, 3 a choice is needed.
