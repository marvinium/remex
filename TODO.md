# TODO

Deferred work that is already thought through. Read this before starting, and delete an entry once it is done.

## Release signing (deferred 2026-11-19)

Do this before the first public release. The installer and the self-upgrade check only a sha256 from the same GitHub release. So whoever can publish there can push any binary to every installed copy within a day.

1. **Key**: the maintainer runs `ssh-keygen -t ed25519 -f ~/.ssh/remex-release -C remex-release`, keeps the private key off GitHub, and backs it up offline. A lost key means installed copies stop upgrading until users rerun the installer.
2. **One public key**: commit its public half as `scripts/release-signing.pub`. Embed it in the binary with `include_str!`, and let `scripts/site.sh` fill it into `site/install.sh` through a placeholder. A test pins that both equal the file.
3. **Sign**: `scripts/release.sh` signs each tarball with `ssh-keygen -Y sign -n remex-release -f "$REMEX_SIGNING_KEY"`, producing `.sig` files. It checks the key against the committed public key, verifies each signature, and adds the `.sig` files to the printed upload command.
4. **Verify**: the installer and the self-upgrade both run `/usr/bin/ssh-keygen -Y verify -n remex-release` against an allowed_signers file holding the public key. A missing `.sig`, a wrong signature, or a missing `ssh-keygen` fails closed: nothing is installed or replaced. macOS ships `ssh-keygen`, so no crate is added.
5. **Tests**: a release signed with another key, a missing `.sig`, and a tampered tarball with a recomputed sha256 are all refused and leave the install untouched.
6. **Docs**: `references/setup.md` and `references/security.md` say releases are signed and unsigned ones are refused.

## Site launch (deferred 2026-11-12)

All of these happen outside the repository. Do them in order.

1. **Release**: finish Release signing first. Make the repository public, run `bash scripts/release.sh`, and run the `gh release create` command it prints. The installer downloads from the latest release, so the assets must be public.
2. **DNS**: point `remex.run` at GitHub Pages with A records `185.199.108.153` through `185.199.111.153`, and verify it in the account's Pages settings.
3. **Deploy**: run `bash scripts/publish-site.sh`, then set the repository's Pages source to the `gh-pages` branch and turn on Enforce HTTPS. Check that `https://remex.run/install.sh` serves the installer.
4. **Google Search Console**: verify the domain by DNS or an HTML file, and submit `sitemap.xml`. Request indexing for the landing page through URL Inspection, then watch Page indexing.
5. **Bing Webmaster Tools**: submit `sitemap.xml`. Bing feeds Copilot and ChatGPT search, and its AI Performance panel shows AI citations.
6. **IndexNow**: put a key file at the site root. After each deploy, POST the changed URLs to `api.indexnow.org/indexnow`.
7. **llms.txt directories**: submit `llms.txt` to directory.llmstxt.cloud and llmstxt.site, and open a pull request to the llms-txt-hub GitHub repository.
8. **Check citations**: after a few days, ask ChatGPT and Perplexity about Remex and see whether they cite the site.
