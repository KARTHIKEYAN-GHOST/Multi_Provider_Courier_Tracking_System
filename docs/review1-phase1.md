# Review_1, part 1: from a courier's name to its first answer

Before this part, a courier could be added only with its tracking address. Now its name is
enough, and a tracking request for a courier nobody has added starts it, if an organization's
admin or a platform admin asks.

## The flow

1. **Added by its name.** `POST /v1/providers {"name": "Acme Ship"}` (or `admin add-provider
   --name "Acme Ship"`, or a tracking request, see below). The courier is `building` with
   `discovery = searching`. Hosts without an address are refused (they belong to an address).
   The search matches the name's Latin letters and digits, so a name without any needs its
   address (422).
   A row inserted by hand with only `id, code, name, status = 'building'` is searched for too:
   the six timer columns have defaults now (migration 0040).
2. **The site is searched for.** The Engine opens a repair task of kind `discover`. The AI
   repair service answers it without a model, a clone or a login (`ai_repair/discover.py`):
   - **Wikidata first** (no key, no account): an item whose English label holds every word of
     the name and whose description says courier, logistics, delivery and the like (so
     "Blue Dart" finds *Blue Dart Express, Indian logistics company*, not *Blue Dart
     Aviation, Indian airline*; an exact name first), and its official website (P856;
     preferred entries first, deprecated ones never), asked for over https. It must pass the
     same rules as a search result (no social network page, no portal) and carry the name in
     its domain or on its page. People curate Wikidata, so a look-alike that ranks well in
     search results does not get there;
   - **otherwise two web searches on Tavily** (`TAVILY_API_KEY`): candidates are https
     addresses on public names **whose domain carries the courier's name**; aggregators,
     tracking portals and resellers named after the courier (`<name>tracking.com`,
     `<name>-parcels.com`, `<name>customercare.com`; `<name>courier.com` stays allowed),
     marketplaces, social networks, punycode (look-alike) names and hosts an admin rejected
     are dropped; fixed rules rank them (the whole name in the domain counts most);
   - the best three are fetched, each through the agent's fence (only that host; redirects
     only over https within the same domain; a name resolving into this machine is refused);
   - a task has two minutes in all (a site sending a byte at a time cannot hold the service),
     pages are read uncompressed and at most 512 KiB;
   - the first that answers is reported to the Engine (`POST /internal/v1/repairs/{id}/found`,
     with the claim token) as `https://host/path` (no query: it came from a stranger; the
     whole address stays in the evidence), with what the checks saw and where it came from
     (`source`: wikidata or web search). A failed search counts as a failed try (three, then
     the courier fails).

   Small couriers are often in neither: Wikidata does not know them, and web results show
   only tracking portals. A name under three letters (after words like "Courier") is not
   matched against domains, and a courier whose domain does not carry its name (say
   `tpcindia.com` for "The Professional Couriers") is not found by the web search. Then the search fails honestly rather than propose a look-alike, and
   the courier is added with its tracking address.
3. **A platform admin approves.** The courier waits (`discovery = waiting`) and the alert
   `domain_waiting` is raised. Only a platform admin sees and decides:
   - `GET /v1/providers/{code}/discovery` (or `admin list-discoveries`): the site and checks;
   - `POST /v1/providers/{code}/discovery/approve` (`admin approve-site --code ...`), with an
     optional `tracking_url` of the admin's own instead;
   - `POST /v1/providers/{code}/discovery/reject` (`admin reject-site --code ...`), with an
     optional reason. The host is never proposed again; after three rejections the courier
     fails. `admin retry-provider` starts a fresh search; rejected hosts stay rejected, and
     each round allows three more rejections.
4. **Built as before.** The approved address becomes the courier's tracking address and its
   only host, and the build task opens with exactly that fence.

## An unknown courier in a tracking request

`POST /v1/tracking-requests` takes an optional `provider_name`. When the `provider_code` is
unknown:

- an organization's admin or a platform admin: the courier is added by that name (the code's
  own when left out) and the request waits like any request for a courier being built
  (`201`). It counts toward the organization's five new couriers a day; a code no courier can
  have stays unknown (`404`); a bad name is `422` on `provider_name`; a code another
  organization is adding stays `404`, as unknown as one nobody added (bug fixes 4c4);
- a plain user: `404` as before. A typo must not start a search and a build.

## Why a person approves

The approved host becomes the fence of everything that follows: the AI's reach while it
builds, and the adapter's in production. A look-alike domain or a reseller ranking well in
search results must never get there by itself. What the service saw is shown to the admin as
data; it was read from search results and a stranger's page.

## Safety

- The Engine takes only a public `https` address of at most 500 characters, never one an admin
  rejected for this courier, and evidence that is a JSON object of at most 16 KiB.
- A discovery task gets no login and no trial numbers, and can never be ended as `published`
  (the database refuses it too); it ends `done`, which no pull-request handling looks at.
- The alert carries the host only, never the path or query.
- A search uses no model: it neither counts toward `AI_TASKS_PER_DAY` nor waits for it.
- The Tavily key is a setting of the repair service only; it is sent in its header, and never
  into the evidence, a log line or a failure reason. Wikidata is asked with a generic client
  name, no personal details.
- Approving and rejecting are audited (`provider.site_approved`, `provider.site_rejected`),
  as is the report (`provider.site_found`).

## Setting it up

Nothing is needed for Wikidata. For the web search, put a Tavily API key into `.env` as
`TAVILY_API_KEY` (tavily.com: sign up with an e-mail address, no card; the free plan has
1,000 searches a month, and a courier takes two) and restart the AI repair service. Without
it, only Wikidata is asked, and a courier it does not know fails with "Wikidata names no site
for this courier, and TAVILY_API_KEY is not set for a web search"; nothing else changes.

Brave was the first choice; it now asks for a payment card even for its free credit, so it
was replaced before this part was released.

## Updating

Deploy the AI repair service together with (or before) the Engine: a service from before this
part fails a `discover` task as "unknown kind of task", and three such failures mark the
courier failed (`admin retry-provider` starts it again).

## Tested

`courier-engine/tests/phase1_discovery.rs` (19 tests: the whole flow, wrong roles, hostile
addresses and evidence, wrong claims, publish refused, rejections, the daily limit, raw rows,
retry, names without Latin letters, the daily allowance) and
`courier-ai-repair/tests/test_discover.py` (38 tests: odd Wikidata answers, the key sent
only to Tavily, Tavily's own refusals, a Wikidata website on a social network or a portal,
deprecated websites, a cargo airline listed first, look-alikes named after the courier, Wikidata's courier item chosen over
namesakes, Wikidata down or its site rejected or not on https, no key, tracking portals (the
results of a real search for Blue Dart), slow and hostile pages, compressed answers,
aggregators, look-alikes,
rejected domains, redirects off the domain or to http, a refusing search API, the fence
refusing a local search address, no login and no clone for a discovery task).
