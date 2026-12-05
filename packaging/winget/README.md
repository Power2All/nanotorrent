# Winget

Package `Power2All.NanoTorrent` in the community repository,
[microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs). Users get it
with `winget install Power2All.NanoTorrent`.

The release workflow (`.github/workflows/publish.yml`, job `winget`) can only
*update* a package that is already there, so the first version goes in by hand,
once. `0.4.8/` holds that version's three manifests, checked against the 1.28.0
schemas and the release's real installer hash.

## The first submission (once)

1. Fork [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) to
   your account (keep the name `winget-pkgs`).
2. In the fork, add the three files from `0.4.8/` under
   `manifests/p/Power2All/NanoTorrent/0.4.8/`, and open a pull request to
   microsoft/winget-pkgs. On Windows, `wingetcreate submit packaging\winget\0.4.8`
   does both steps for you.
3. Microsoft's bot validates and installs it in a sandbox, then a moderator
   merges it. Answer any review comments there.

## After it is merged

1. Create a **classic** personal access token with only the `public_repo`
   scope, and add it to this repo as the Actions secret `WINGET_TOKEN`.
2. Set `winget=true` in `deploy.conf` and push it.

From then on, publishing a GitHub release opens the pull request for the new
version from your fork, with the URL and hash filled in from the release.
To send a release that is already out, run *Publish to AUR, itch.io and Winget*
by hand with its tag.

The `0.4.8/` folder is only needed for the first submission; later versions
are written by the workflow and never land in this repo.
