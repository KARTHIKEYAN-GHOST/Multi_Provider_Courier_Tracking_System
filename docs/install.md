# Installing a server

The server runs the HTTP API (the Engine), its data stores and the couriers' workers in Docker.
Nothing is built on it: CI builds the images and publishes them to GitHub's container
registry, and the server pulls them. Only code is on GitHub; `.env` and every key stay on the
server.

## The install

On a Linux server with Docker (Compose 2.24 or newer, usable by your user without sudo), git
and openssl:

```
git clone https://github.com/KARTHIKEYAN-GHOST/Multi_Provider_Courier_Tracking_System.git
cd Multi_Provider_Courier_Tracking_System
./install.sh --admin-email you@example.com
```

`./install.sh` (or `make install ARGS="--admin-email you@example.com"`):

1. creates `.env` if there is none, from the committed template, with fresh random passwords,
   keys and tokens (never printed, readable by you alone) and the test couriers switched off.
   **Back up `.env`**: without its `CREDENTIAL_MASTER_KEY` the stored courier logins cannot be
   read (change that key only with `make rotate-master-key`, see secrets.md);
2. waits until CI has published the images of the commit you cloned, and pulls them
   (`infrastructure/images.sh`; which ones run is recorded in `infrastructure/images.env`);
3. starts PostgreSQL, RabbitMQ and Redis, gives every worker its own accounts and token, runs
   the migrations and starts the Engine and every courier's worker;
4. starts the AI repair service if `.env` sets it up (`AI_REPAIR_GITHUB_REPO` and a model's
   key, see docs/phase-9.md). It needs an AppArmor profile, which only root can load: the
   script prints the one command to run once, then run `./install.sh` again;
5. sets up the automatic update (below) as the systemd **user** service
   `courier-auto-update`: `~/.config/systemd/user/courier-auto-update.service`, enabled and
   started. A unit file you changed is never overwritten (the new one is written beside it as
   `.service.new`). Without a user manager (or with `COURIER_NO_SERVICE=1`, or as root, which
   it refuses) it prints how to run it by hand instead. If lingering is off it prints the one
   root command that keeps the service running after you log out:
   `sudo loginctl enable-linger <you>`. Start, stop and look at it with
   `systemctl --user start|stop|status courier-auto-update` and
   `journalctl --user -u courier-auto-update -f`;
6. creates the first platform admin, only if there is none, and prints its API key once. It
   is stored nowhere: keep it in a password manager.

Hands-free defaults: the AI repair service uses Claude (`AI_REPAIR_MODEL_SUPPLIER=claude-code`,
the token of `claude setup-token` in `CLAUDE_CODE_OAUTH_TOKEN`) and opens real pull requests
(`AI_REPAIR_DRY_RUN=false`). Nothing it writes runs before you merge its pull request: the
automatic update pulls merged pull requests only. To keep OpenRouter, set
`AI_REPAIR_MODEL_SUPPLIER=openrouter` in `.env`.

Run it again whenever you like: it changes nothing that is in place, never overwrites `.env`,
never changes an existing password, key or token, and never removes data.

The API listens on `127.0.0.1:8080` only. Put an https reverse proxy (Caddy, nginx) in front
of it for the internet, and set `ENGINE_PUBLIC_URL` in `.env` to that https address so webhook
calls carry a link to the waiting challenge.

The demo courier website and the demo and dummy workers are for tests only: a server never
starts them (`make up-test` does, on a development machine or in CI).

Users work with the `courier` command-line tool at the top of the checkout (one Python file,
3.10 or newer, nothing to install). `./install.sh` (or `make install-cli`) links it as
`~/.local/bin/courier`, without sudo, and says so when `~/.local/bin` is not on your PATH yet.
`courier login` asks for their API key (hidden) and keeps it in `~/.config/courier/key`,
readable by them only; then `courier track "Sky King" AB123456789`. From
another machine set `COURIER_URL` to the server's https address: plain http to another machine
is refused, as the key would travel readable. Platform admins approve the website found for a
new courier with `courier approve <courier>`. Everything else: [courier-cli.md](courier-cli.md).

## Once on GitHub

- **Let the server read the images.** CI publishes four packages on the first push to main
  after this change: `<repository>-engine`, `-adapters`, `-browser-adapters` and `-ai-repair`
  (GitHub: your profile, Packages). They start private. Either make each one public (Package
  settings, Change visibility, Public), or keep them private and log the server in once with
  a token that may only read packages (a classic personal access token with `read:packages`):
  `docker login ghcr.io -u <your GitHub name>`. The install says so when it cannot read them.
- **Give CI its own push token, usable from main only.** Make a classic personal access token
  with only `write:packages`. In the repository: Settings, Environments, New environment
  `images`; under Deployment branches and tags choose Selected branches and add `main`; add
  the environment secret `GHCR_PUSH_TOKEN` with that token. Until it exists, the job "Publish
  the images" fails and says so.
- **Let the repository's own workflows only read the packages.** For each of the four packages
  (after the first publish): Package settings, Manage Actions access: give this repository the
  role Read (not Write or Admin; turn off "Inherit access" if it is shown). Otherwise any run of
  the repository, a pull request's too, could push an image the server then runs: a pull
  request's own copy of ci.yml can ask for `packages: write`. The AI repair service's token
  must not have `write:packages` either.
- **Require the CI checks before merging into main** (Settings, Branches, the rule of main):
  images are published only for a commit whose tests all passed.

## How updates arrive

`infrastructure/auto-update.sh` follows main on GitHub. It runs as the user service
courier-auto-update (install.sh); by hand: `make auto-update`. When a pull request was merged and its commits pass the gate and the checks, it waits
until CI has published the images of the new commit (at most 30 minutes,
`AUTO_UPDATE_IMAGE_WAIT_S`), pulls them and restarts only the services whose image or settings
changed. If the images never appear (CI failed), nothing is deployed and what is running stays
as it was; the next merge brings images of its own.

Every commit on main gets its own CI run, so each one gets its images. Once a week CI builds
every image again from fresh base images (security fixes of Debian, Python, Rust); servers get
them with their next update.

By hand: `git pull`, then `make deploy` (the images of the commit you are on; `COURIER_TAG=<commit>`
for another one).

The automatic update runs `make check-update` and `make deploy` on the server: it also needs
make, [uv](https://docs.astral.sh/uv/), bubblewrap and the browser of `make setup-browser`
(the install itself needs none of them), and `AUTO_UPDATE_AI_LOGIN` in `.env`.

## Development

On a development machine, `make up` (and `up-test`, `smoke`, `up-ai`, `check-ai`) builds the
images from the working tree under the same names, even where `infrastructure/images.env`
exists: only `make deploy` and `./install.sh` run the published images it records
(`USE_PUBLISHED=true` makes another target run them). `COURIER_BUILD_LOCALLY=true` makes
`make deploy` and the automatic update build them here instead of pulling (CI's container test
does that). Images are published for main only: following another branch
(`AUTO_UPDATE_BRANCH`) needs `COURIER_BUILD_LOCALLY=true`, which `stack.sh follow` sets.
