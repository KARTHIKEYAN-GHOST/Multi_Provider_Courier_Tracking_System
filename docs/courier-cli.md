# The `courier` command-line tool (also `daf`)

There is no web application. The server has an HTTP API, and `courier` is the tool people use
with it. It is a single file at the top of the checkout (`./courier`). It needs Python 3.10 or
newer and the standard library only, so there is nothing to install. `./install.sh` and
`make install-cli` link it as `~/.local/bin/courier` and `~/.local/bin/daf` (no sudo; an existing file there that is
not this link is kept) and say when `~/.local/bin` is not on your PATH yet.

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

## Any task

Tracking a parcel is one task. `courier tasks` lists every task the system does.

```
courier tasks                       # all of them
courier tasks demo-desk             # what one needs
courier run demo-desk summary text="one two three"
courier runs                        # yours, newest first
courier result 0193a1b2             # the result, or why there is none
```

A file is given by its path, a result can be sent on, and a task can run at set times (DAF Phase 15):

```
courier run demo-desk report orders=orders.csv week_ending=2026-12-13 --deliver folder --deliver email
courier result 0193a1b2 --save results/
courier delivery 0193a1b2 send folder           # or: arrived
courier schedule demo-desk summary text="one two" --every weekday --at 08:00 --deliver email
courier schedules
courier recipients add books@partner.example.com   # an organization's admin
```

In a terminal, a missing input is asked for, the run is waited for, and whatever the site asks (a
code, a picture check, a sign-in) is asked right there. Something that cannot be undone is
confirmed first; a script adds `--yes`. A task that cannot be done prints the reason and exits
with 1. `--json` prints the server's answer. See [general-tasks.md](general-tasks.md).

A task the system does not have is asked for, and the AI builds it:

```
courier ask "the price of a book at www.examplebooks.com"
courier asked                       # what you asked for, and where it stands
courier asked 0193a1b2 --approve title="Emma"
```

In a terminal `courier ask` waits for the draft, shows it, asks for your approval and an example, and
passes on what the AI needs to know while it builds.

## Tracking

```
courier track "Sky King" AB123456789
courier track sky king AB123456789 --ref "order 7"
courier track "Sky King" AB123456789 --extra
courier track "Azeem Transport" "IND-67101 (LR)"
courier track Delhivery "319823622 (LRN)"
courier details 0193a1b2   # the more some couriers show after your mobile number and a code
courier track "Azeem Transport" --number "IND 67101/A"
courier track "Sky King" 12345 --force
```

The last word is the tracking number and the words before it are the courier's name, in any
spelling ("SkyKing", "sky king" and "SKY-KING" are one courier). A number may hold letters of
any script, digits, spaces and symbols such as `# + / \ ( ) : , & ' @`, up to 100 characters:
put it in quotes, or give it with `--number`. A label word the shell split off is kept with it
(`LR IND-67101`, `LR: IND-67101`, `IND-67101 (LR)`); the server takes the label (LR, AWB,
docket, consignment, C-note, waybill, GR, bilty; LRN is an LR) off the number and shows it
beside it. Give the kind when a courier tracks each kind apart (Delhivery: an LRN is not an AWB):
the system then looks the number up as that kind. A number the courier did not know, sent again
with its kind, is looked up again. ASCII
letters are sent in upper case; spaces inside become one; `ab-12` and `AB 12` are one parcel.

A number that cannot be one is refused at once with the rule it breaks (422, shown as
`courier: tracking_number: ...`): empty, longer than 100 characters, no letter or digit, or
holding control, invisible or text-direction characters or a line break inside. The number is
never repeated in the message.

When a courier's reader knows what its numbers look like and yours looks different, the server
asks first (`409 number_format`, with an invented example). In a terminal, `track` asks "Send it
anyway? [y/N]"; outside one it exits with code 3. `--force` sends it without asking.

A courier that answers that it does not know the number shows the stage `number_not_found`
("<courier> does not know number <number>: check it and try again."). It is looked up again by
itself after 2, 6 and 24 hours (a new consignment can appear hours after booking), then no more;
a refresh (`POST /v1/tracking-requests/{id}/refresh`) asks once more. This never starts a repair of the courier's
reader. What happens with the courier's name:

- A name the system knows: the parcel is looked up.
- A name it nearly knows (a typo in a word, words run together or split, "Limited" or "Pvt
  Ltd" left out or added): it asks "Did you mean one of these couriers?" and lists them, live
  couriers first, one still being set up marked so. Pick one by its number, or `n` for "none
  of these: a new courier". Outside a terminal it prints them and exits with code 3. The
  spelling you picked a courier for is remembered for your organization: next time it finds
  that courier without asking. A courier that failed or has no online tracking is offered
  only on its exact name.
- More details: some couriers (Delhivery) show the basic tracking to anyone and the full
  history only after the mobile number or e-mail given at booking and a code they then send
  there, or your sign-in with them. `courier track` prints the basic result first, then asks
  "Get them now? [y/N]"; on a yes it asks for your number (or e-mail, or sign-in) alone, then,
  once the courier has sent it, for the code, and prints the full history. Each may be skipped
  with Enter. `courier details <id>` does it later. Your number, e-mail and password are used
  for that lookup only. Couriers that show everything ask nothing (2026-12-10).
- A name nobody knows: it says "... is a new courier: the system finds its website and sets
  its tracking up." and starts it, without a question (2026-12-10; `n` in the list above is the
  same). The system finds its website by itself, proves
  it with your number, and learns to read its tracking; nobody has to approve anything. You see
  the first result as soon as the system has read your parcel (stage `first_result`), and the
  lookup goes on by itself. `courier list` shows where it stands.

In a terminal, `track` does everything in one command (2026-12-09): while the parcel is being
looked up it asks again every 5 seconds, for 45 minutes of waiting at most (a new courier's
first build can take 10 to 20), says each new message once and, while nothing changes, a short
"Still working on it" line each minute. Whatever the courier asks for on the way is asked right
there, as a website would: a picture check (shown in the terminal, or saved and opened), a
one-time code sent to you, a sign-in (the email or username visibly, the password hidden), your
login when the courier needs one, and the questions the first build of a new courier asks you
(with the warning that the AI wrote them). A wrong answer brings a new question, which is asked
too; an expired one is not. One that only the service's staff may answer (on the service's own
account) is said once, and the waiting goes on. The history (with each event's place) is
printed as soon as there is one: the first result, the status, or a plain error. Waiting stops
early only when nothing will change within the wait (a next try hours away). Ctrl+C stops the
waiting only; the lookup goes on, and `courier show <id>` shows it later (its `Next` line names
the command that gives what it waits for). Outside a terminal, and with `--json`, it answers
once and returns, and asks nothing.

A name alone (`courier track "Sky King"`, no number) finds the courier, or starts finding it,
and asks for a number: "Found Sky King (skyking.example); send a tracking number to track." In
a terminal it waits while the courier is looked for (every 5 seconds, at most 3 minutes), says
each change once, and then asks "Tracking number (Enter to skip):" and tracks the number typed
there exactly as `courier track` would. Unquoted words whose last has no digit (`courier track DHL ABCXYZ`) are
looked up first, read-only: when the whole text names a courier it is a name alone; when the
words before the last name one, the last word is the number; otherwise a last word that looks
like a code (no small letters, or symbols) is the number, and a note on stderr says so. Quote a
name, or give `--number`, to be sure. A label with its word (`LR No. 12345`, `AWB Number 12345`)
stays with the number.

`--extra` asks for anything else the courier gave you. Press Enter to skip a question. The API
key, token, password, client secret and account or customer code are typed hidden. Username,
client id, a link and other tracking numbers are typed visibly. Secret values go only into the
request to the server. There they are stored encrypted and **held**: they are not used, and
nothing is sent to any website, until the system has proved the courier's website with a
lookup of a requester's own number (Phase 9; a platform admin's approval does too).
If the website cannot be confirmed, your login is never sent and the request says so. Your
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
terminal, `track` asks for it right there (as `login-for` does) and waits for the result;
otherwise it prints the command:

```
Request 0193a1b2-... is kept. this courier needs a login, and your organization has none stored; ...
Give it later with: courier login-for 0193a1b2-...
```

## Giving a login for a request

```
courier login-for 0193a1b2       # an id, or its start as courier list shows it (6+ characters)
```

It shows the request's stage and asks only for what the courier needs (the kinds the Engine
names: an API key, a token, a username, a password, a client id or secret, an account code).
Secret ones are typed hidden; a username and a client id visibly. Without named kinds it asks
for everything `--extra` asks for, except more tracking numbers. Values are never taken from the
command line. They are stored encrypted in your organization's scope, never another
organization's, and released at once where the courier's site is trusted: a platform admin
approved it, it is your organization's own address, or the system proved it (Phase 9). The answer prints "Stored encrypted." and the request's
new stage; in a terminal the result is then waited for and printed, as `track` does. A
platform admin (no organization) is told to store the platform's login with
`courier-admin set-credential` instead: a typed secret never becomes everyone's login. At most
10 per request and day.

## Following your requests

```
courier list               # your requests: ID, COURIER, NUMBER, STAGE, LAST UPDATE
courier list --all         # an organization's admin: every request of the organization, with BY
                           # (a platform admin: every user's)
courier show 0193a1b2      # one request (an id, or its start as courier list shows it) and its history
courier show 0193a1b2 --detail   # a platform admin: also the system's own step behind it
```

STAGE is plain (Phase 9): what the system does in the background (finding the site, building
and reviewing the reader, repairs) is not yours to follow. It is one of:

| Stage | Meaning |
|---|---|
| `looking_up` | your parcel is being looked up (the system may still be learning the courier; a held login is said to go only to the courier's own website). When the system could not learn the courier yet, it says so and when it tries again by itself; `courier track` then stops waiting and says where the result comes. Times are shown in your computer's local time |
| `first_result` | the system read your parcel while learning the courier: the status shown; it is checked again by itself |
| `tracked` | the parcel's status and last update |
| `lookup_failed` | the lookup did not work and the courier never showed the parcel: the message says why, and when it is tried again by itself; if it is not, `courier track` with the same number looks again |
| `needs_login` | the courier needs your login (the kinds asked for are shown): `courier track` asks for it; else `courier login-for <id>`. Also while a new courier is first built: the build waits for it (2026-12-09) |
| `login_refused` | the courier refused the stored login |
| `needs_person` | the courier asks a person for a one-time code, a picture check or a login ("<courier> asks for a picture check."): `courier track` asks it in place; else `courier answer <id>` when it is yours to answer; a sign-in on the service's own account is the service's staff's ("<courier> asks the service's staff to sign in; the lookup goes on by itself once they do.") — a one-time code or picture check on it is yours to answer. While a new courier is first built, its build asks you the same way (2026-12-09) |
| `number_not_found` | the courier does not know the number; it is looked up again by itself a few times |
| `no_online_tracking` | the courier has no online tracking: ask them and record what they say with `courier update` |
| `site_not_confirmed` | the courier's website could not be confirmed, so your login was not sent anywhere |
| `not_available` | the courier's tracking cannot be read right now; try later, or record what they tell you with `courier update` |
| `courier_unreachable` | the courier's website does not answer; it is asked again by itself at the time shown |
| `bot_wall` | the courier's website blocks automated tracking: ask them, or record what they say with `courier update` |
| `retired` | the courier closed its tracking; the message names the courier that took over, if any |

`courier list` shows each id as long as it takes to tell it apart from the others: ids made
within about a minute share their first 8 characters (Phase 10). A saved picture of a challenge
is named after its whole id. `courier show` prints each event's place after its description
(`at Ambala, Haryana, IN`, or the courier's own words for it). A status recorded by hand on a
courier the system cannot read yet says when it tries again, not that the parcel is checked.

`courier show` also marks, in the history, a date the courier gave without a time
(`2026-11-25 (time not given)`), a status it gave with no date at all (`undated (seen ...)`) and an
event the courier stopped showing (`(withdrawn by the courier)`: kept, no longer the status). A
`tracked` message names the courier's newest wording when it is not classified yet
(`Sky King says "Held at customs" (not yet classified).`). When the wording most likely means
a status (a new courier's own words, which wait for an admin-approved mapping, or what the AI
proposed and no admin decided yet), that status is shown as provisional and never applied:
`Status: out for delivery (provisional: Sky King says "out-for-delivery")`; `courier show`
prints it on its `Status` line too (2026-12-09), and `Asked as` shows the spelling the
courier knows a number by when it is not as typed (left zeros added once, Phase 9 A12). A number
of a known format whose check digit is wrong (UPU postal, UPS, sea container, air waybill) is
accepted with a `warning:` on stderr; a number the courier does not know that looks like another
format says so. A phone number or an e-mail address given as the number is kept private to your
organization.

A platform admin's view also carries `detail_stage` and `detail_message`: the backend step
(`searching_site`, `waiting_site_approval`, `building`, `waiting_review`, `deploying`,
`needs_host`, `retry_scheduled`, `site_not_found`, `failed`, `under_repair`, `switched_off`,
and the plain ones above).

## Recording what a courier told you

```
courier update 0193a1b2 "Reached Chennai hub" --status in_transit --place Chennai
courier update 0193a1b2 "they will call back tomorrow"            # a note: no status
courier update 0193a1b2 "delivered to the neighbour" --status delivered --at "2026-12-08 15:30"
```

For a courier with no online tracking (or one that is late online), record what it said by
phone or at its counter. Status is one of `created`, `picked_up`, `in_transit`,
`out_for_delivery`, `delivered`, `returned`, `exception` (left out: a note). `--at` is an
RFC 3339 time (`2026-12-08T10:00:00+05:30`) or `YYYY-MM-DD HH:MM` in your computer's local time;
left out, now. The request's owner or an admin of the owner's organization may record one. The
update is your organization's own: another organization following the same number never sees
it, and it never changes what the courier itself says (its lookups go on). `courier show` marks
it `(manual, <who recorded it>)`, and the request's status shows the newer of the courier's
status and your organization's update. The same update twice is stored once; a request holds
at most 500. API: `POST /v1/tracking-requests/{id}/updates` with `description`, and optionally
`status`, `place` and `occurred_at`.

## Challenges

```
courier challenges             # codes, picture checks or logins a courier asks a person for
courier answer <id>            # answer one (the start of its id is enough when no other shares it)
courier answer <request id>    # or give the request's id, as courier track shows it (2026-12-09)
```

`courier answer` takes a challenge's id or a tracking request's (or the start of either): for a
request it answers the one challenge waiting on that request's behalf that you may answer (its
lookup's, or a question of its courier's first build); with several it lists them and you pick
one by its id; with none it says so, or that the service's staff answer it. Another
organization's request is as unknown as one that does not exist (`GET
/v1/tracking-requests/{id}/challenges`); a platform admin answers any. In a terminal, after the
answer is sent (or when the staff answer it), `answer` waits for the request's result and
prints it, asking whatever comes next, exactly as `courier track` does (2026-12-09).
`courier track` itself asks every challenge in place, so `answer` is for a request you are
not waiting on in a terminal.

Each challenge shows the courier, the number, the time left (`answer before 14:05 (in 9 min)`)
and what the answer looks like (`expects 6 digits`, `expects 4-6 letters or digits`, `expects
1-64 characters`). A question the AI asks while it builds a courier's adapter carries the line
"Written by the AI from <courier>'s website, which anyone could have changed: answer only what
you expect." `answer` checks the typed answer against that format before it sends anything and
asks again (three times at most) instead of spending one of the challenge's tries; an expired
challenge says "This challenge has expired." and asks nothing.

A picture (a CAPTCHA) is shown inside the terminal when it can be:

1. kitty's graphics protocol (kitty, WezTerm, Ghostty) or iTerm2's inline images (iTerm2,
   WezTerm), judged from the environment only (no question is sent to the terminal); never
   inside tmux or screen unless `COURIER_GRAPHICS=kitty` or `COURIER_GRAPHICS=iterm` forces it;
2. else a PNG drawn with coloured half blocks, on a terminal with 24-bit or 256 colours (the
   picture is decoded by the tool itself: 8-bit PNGs only, at most 4096x4096 pixels and 2 MB,
   every check sum checked, a picture that inflates beyond its size refused);
3. else `chafa`, `viu` or `img2sixel` when installed (run on a private temporary copy, removed
   afterwards, ten seconds at most, never through a shell);
4. else it is saved as `./challenge-<id>.png` (or `.jpg`, `.gif`, `.webp`), readable by you only,
   and opened in your picture viewer when there is a desktop. An existing file is never
   overwritten.

Then the answer is typed at the `Answer:` prompt. Fields marked secret are typed hidden.

## A courier's website: chosen by the system, overrides for platform admins

The system finds a new courier's website by itself (Phase 9): Wikidata, domains made from the
name, a keyless web search (and Tavily when a key is set). The Engine checks every candidate from
its address alone (no IP or look-alike name, no shared hosting or paste site, the courier's name
in the domain, not within two edits of another live courier's domain) and chooses the first
that passes; the build proves it (a made-up number "not found", the requester's number found).
A platform admin is told which site was chosen (alert `site_chosen`) and can override:

```
courier candidates skyking                  # the sites found, those dropped and why, failed proofs
courier approve skyking                     # make the chosen site your own approval
courier approve "Sky King" --url https://www.skyking.example/track   # your own address instead
courier reject skyking --reason "a shop, not the courier"
```

The courier is named by its code or its name. Before you are asked, `approve` and `reject` show
the site, how it was found, the official website, the page title, and whether users gave
secrets for it. A site in use but never approved by a platform admin (an organization admin's
address) is **confirmed** instead, which releases the users' held secrets. `--yes` skips the
question. Rejecting a chosen site builds the next candidate (or searches again); rejecting the
site of a live courier built on it switches the courier off, and its users see
`not_available`.

Approving opens the site's registrable domain to the AI (`live.skyking.co` approved: any host
under `skyking.co`, for requests without secrets); on shared hosting or a public suffix only
the exact host, and the answer says so.

The same endpoints are in the API: `GET /v1/discoveries`, `GET /v1/providers/{code}/discovery`
(with `candidates`, `site_secret_safe`, `site_proven_at`; `evidence.dropped` and
`evidence.proof_failed`), and `POST /v1/providers/{code}/discovery/approve`, `/reject` and
`/confirm`. From the server's own command line they are `admin list-discoveries`,
`approve-site`, `reject-site` and `confirm-site`.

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

## Couriers with no online tracking, and failed builds (platform admins)

```
courier no-tracking "Azeem Transport Company" "they said on the phone they have none"
courier retry azeemtransport
```

Some couriers have no online tracking at all. The system says so by itself in two narrow cases:
the search found no website of the courier's own (and no tracking portal lists it), or its own
website shows no way to track a consignment; or the AI, building it, looked at its site and found
none. A platform admin can say so too (`no-tracking`, from building or failed). Such a courier
is not built; requests for it are kept and told plainly, and anyone typing its exact name joins
it. It is looked at again after 60 days (`ENGINE_NO_TRACKING_RECHECK_DAYS`, 30-365), only while
somebody waits on it; a re-check that finds nothing goes back to "no online tracking".

A failed build starts again by itself after 1, 3 and 7 days (three tries each), only while
somebody waits on it; after that it stays failed. A rejected site, a missing or refused login,
or a courier whose merged adapter waits to be deployed is never retried by itself. `courier
retry` starts a failed courier's build at once (the rounds count from one again) or re-checks
a courier with no online tracking at once. It refuses a courier whose adapter was merged and
waits to be deployed (a second build would make a second adapter): check that the automatic
update runs. The courier is named by its code or its exact name, never a near one. API:
`POST /v1/providers/{code}/no-tracking` (`{"reason": ...}`, optional) and
`POST /v1/providers/{code}/retry`; anyone but a platform admin gets 404. From the server's own
command line: `admin no-tracking --code X [--reason TEXT]` and `admin retry-provider --code X`.
`GET /v1/providers` shows a platform admin `no_tracking_reason`, `recheck_at`, `build_round` and
`next_round_at`.

## Logins, people and couriers that leave

```
courier login skyking --expires 2027-01-31     # an organization's admin: your organization's login
courier logins                                 # what is stored, by whom, last used; never a value
courier login-remove skyking [--yes]           # take your organization's login back; it is erased
courier disable-user leaver@acme.example --transfer-to colleague@acme.example
courier api-keys [--email E] [--org NAME]      # prefixes, users, last use; never a key
courier retire skyking --successor skyqueen    # platform admins: the courier closed its tracking
```

`courier login <courier>` stores your organization's own login for a courier (typed hidden, the
kinds the courier asks for); with `--expires` a warning is sent 7 days before (an alert, and
`login.expiring` on your webhook). `courier login` alone still signs the tool in. A refused
login raises one alert and `login.refused` on the login's organization's webhook only.
`disable-user` stops a user's keys at once and moves their requests to a colleague of the same
organization (or ends them); an organization's admin may disable only the other users of their
organization. An organization's admin may also cancel a colleague's request
(`DELETE /v1/tracking-requests/{id}`). `retire` switches a courier off: its requests stay
readable and say it closed its tracking (naming the successor), nothing is looked up any more.
From the server's command line: `admin set-credential --expires`, `admin retire-provider --code
X [--successor Y] [--reason TEXT]`, `admin disable-user --email E [--transfer-to E]`, `admin
list-api-keys [--email E] [--org NAME]`, `admin disable-organization --name N` and `admin
enable-organization --name N` (its status only: issue new keys). API: `PUT
/v1/providers/{code}/login` takes `expires_at`, `POST /v1/users/{id or email}/disable`
(`{"transfer_to"}` optional), `GET /v1/api-keys`, `POST /v1/providers/{code}/retire`
(`{"successor", "reason"}`, platform admins; 404 for anyone else).

An organization's webhook is also told `shipment.status_changed` (its own request ids, the new
and previous status; no number or wording) whenever a shipment its users follow changes status.

## The API underneath

`POST /v1/tracking-requests` takes `provider_name` (or `provider_code`), `tracking_number`, and
optionally `reference`, `new_courier`, `force` (send a number of another format anyway) and
`extras`. A request's view carries `number_type` when the number was given with a label. `extras` holds the fixed slots `api_key`,
`token`, `username`, `password`, `client_id`, `client_secret`, `account_code`, `link` and
`extra_tracking_numbers` (at most 5, each its own request). The answer adds `stage`, `message`,
`provider_name`, the names (never the values) in `secrets_held`, and `extra_requests`.
A name no courier has answers `409 unknown_courier` (`details.name`) and starts nothing until
the body says `new_courier: true` (2026-12-09). A near name answers `409 did_you_mean` with
`details.candidates` (`code`, `name`, `status`); sending the pick as `provider_code` together
with the typed `provider_name` remembers that spelling for the caller's organization.
`POST /v1/couriers/find` (`{"provider_name"}`, Phase 9; `new_courier` and, for a pick,
`provider_code` as above) finds or starts a courier by its name alone and answers `code`, `name`, `state` (`ready`, `found`, `looking`, `no_online_tracking`,
`not_available`), `site` and `message`; `GET /v1/couriers/find?code=...` (or `?name=...`) asks
again without starting anything. A request's view carries `stage` and `message` for everyone
(a plain sentence, never a command), `next` when it waits for something the caller can give
(`courier answer <id>`, `courier login-for <id>`), and, for a platform admin, `detail_stage` and
`detail_message`. `GET /v1/tracking-requests?scope=organization` is an organization admin's
view, `?scope=all` a platform admin's (every user's, with `requested_by`); a platform admin
also reads any request, its events, jobs and `/challenges` (2026-12-09). A challenge's view
carries `request_id`: the caller's own request it waits on behalf of, if any. An organization's
admin may also read a member's request, its events and its jobs, and cancel it (Phase 9), but
cannot refresh it. A request's view carries `courier_says` (the courier's newest wording, its
time and whether it is classified) and `looked_up_as` when set; an event carries
`time_precision` (`exact`, `date`, `none`) and `withdrawn`; the answer to a new request may carry
`warnings` (`check_digit`). A refresh of a courier whose site does not answer is `409
courier_unreachable` with `retry_at`.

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
