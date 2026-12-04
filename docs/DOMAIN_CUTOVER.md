# Move Wefti to wefti.dev

## Cutover checklist

1. Record the current Pages settings, Domain Name System (DNS) records, and deployment commit. Verify ownership of `wefti.dev` in the Wefti GitHub organization.
2. From the repository root, review the dry run. Apply the same arguments to prepare the site and package metadata.
3. Run the checks below. Set the custom domain in **Settings → Pages** for `wefti/wefti`. Point the primary DNS records to GitHub Pages. Deploy the prepared commit.
4. Wait for the Pages certificate. Enable **Enforce HTTPS**. Check the primary site and the old project paths before you enable the secondary redirect.
5. Check the secondary redirect. Submit the sitemap in Google Search Console and Bing Webmaster Tools.

```sh
python3 scripts/cutover-domain.py --domain wefti.dev --secondary wefti.org --dry-run
python3 scripts/cutover-domain.py --domain wefti.dev --secondary wefti.org --apply
python3 scripts/cutover-domain.py --domain wefti.dev --secondary wefti.org --dry-run
```

The last command must report `0 files would change.` The first two commands require Python 3.11 or later and `rsvg-convert` or ImageMagick with SVG support. The script checks the changed files before it writes them. If a file has unstaged changes, review and stage the file first. The script writes local files. Use the steps below for account and DNS changes.

## Check the local deployment files

```sh
git diff --check
python3 -m unittest discover -s tools/measure -p test_site_seo.py
python3 -m unittest discover -s tools/measure -p test_generate_manifests.py
python3 -m unittest discover -s tools/measure -p test_package_metadata.py
```

Review canonical links, sitemap URLs, package homepages, and the social images in the diff. Atom feed IDs stay stable so existing feed readers can identify the same entries. The Pages workflow copies both installers into the deploy artifact before it runs the SEO checks.

## Configure GitHub Pages and DNS

In the organization Pages settings, add the GitHub TXT challenge to verify the primary domain. Save `wefti.dev` in the project repository's Pages settings before you point the domain to GitHub. The local `site/CNAME` records the intended host for the workflow. The Pages settings control which domain GitHub serves. [GitHub domain verification](https://docs.github.com/en/pages/configuring-a-custom-domain-for-your-github-pages-site/verifying-your-custom-domain-for-github-pages) · [GitHub Pages domain setup](https://docs.github.com/en/pages/configuring-a-custom-domain-for-your-github-pages-site/managing-a-custom-domain-for-your-github-pages-site)

For the apex `wefti.dev`, use the A and AAAA addresses in the GitHub instructions, or use an ALIAS or ANAME record for `wefti.github.io` if your provider supports it. Use DNS-only mode on the primary during certificate setup. If you serve `www.wefti.dev`, use the GitHub-documented CNAME record. Use records for the exact hostnames. The `.dev` domain requires a valid HTTPS connection in browsers.

Set up HTTPS for `wefti.org` and every secondary alias that you publish. In Cloudflare, proxy the secondary DNS records and add a Single Redirect rule for the secondary hosts. Select status 301 or 308 and enable **Preserve query string**. Use this dynamic target expression. An equivalent HTTPS redirect provider can use the same mapping. [Cloudflare redirect rules](https://developers.cloudflare.com/rules/url-forwarding/single-redirects/)

```text
concat("https://wefti.dev", http.request.uri.path)
```

The old Pages project URL should redirect to the new path without the `/wefti/` prefix. Check the actual response before you rely on this behavior. If GitHub preserves the prefix, use a prefix-removal redirect on a service that can receive the affected request. The organization site at `wefti.github.io` has its own repository. Check its home page, robots file, and text references. Update the handoff and stale reference files in that repository as part of the move. Keep redirects available for at least one year. [Google site move guidance](https://developers.google.com/search/docs/crawling-indexing/site-move-with-url-changes)

## Verify from a public client

```sh
legacy_host='wefti.github.io'
legacy="https://$legacy_host/wefti"
primary='https://wefti.dev'

curl -fsS "$primary/robots.txt"
curl -fsS "$primary/sitemap.xml"
curl -fsS "$primary/benchmarks.html" | rg 'rel="canonical"|id="synthetic-configure"'
curl -fsS "$primary/dashboard.html" | rg -F 'rel="canonical"'
curl -fsS "$primary/dashboard.html" | rg -F '27,953 / 27,953'
curl -sSIL --max-redirs 5 "$legacy/benchmarks.html?x=1"
curl -sSIL --max-redirs 5 'https://wefti.org/benchmarks.html?x=1'
curl -sSIL --max-redirs 5 'http://wefti.org/benchmarks.html?x=1'
curl -sSIL --max-redirs 5 "$legacy/missing/nested/path"
curl -fsSL "$legacy/install.sh" | cmp - scripts/install.sh
curl -fsSL "$legacy/install.ps1" | cmp - scripts/install.ps1
curl -fsS "$primary/data/facts.json" | cmp - site/data/facts.json
curl -fsS "$primary/feed.xml" | cmp - site/feed.xml
curl -fsS "$primary/wasm/wefti_wasm.wasm" | cmp - site/wasm/wefti_wasm.wasm
curl -fsS "$primary/assets/og-card.png" | cmp - site/assets/og-card.png
```

Confirm the two installer URLs return the expected bytes. Each benchmark redirect must end at `https://wefti.dev/benchmarks.html?x=1`. The missing path must end with HTTP 404. Check links and styles on that 404 page. Record the redirect headers for each old sitemap URL. Check that the canonical pages and machine files return HTTP 200 with the expected media types.

## Verify ownership in search tools

- For a Google Search Console Domain property, add the provider's DNS TXT record. For a URL-prefix property, pass the original file to `--google-verify`, or pass the value of the issued `google-site-verification` meta tag. Use the same options in the dry run and apply. [Google ownership verification](https://support.google.com/webmasters/answer/9008080)
- In Bing Webmaster Tools, use the offered DNS or XML method, import a verified property, or pass the issued meta token to `--bing-verify`. Check the verification response on the new host. [Bing Webmaster Tools](https://www.bing.com/webmasters/)
- Submit `https://wefti.dev/sitemap.xml` in both services. Use URL Inspection on the replacement guide, benchmarks, compatibility report, and install page. The Google Change of Address tool does not apply to the old path-level property. [Google Change of Address](https://support.google.com/webmasters/answer/9370220)

Export the old and new property baselines. Keep separate measures for indexed URLs, non-brand impressions, clicks, and citations in search-enabled assistants. Use the same queries and locale at 28 and 56 days. Check whether citations identify the measured release and its limitations.

## Enable IndexNow

Pass `--indexnow-key` with the hexadecimal key to publish its exact contents in a root text file. The current repository also has a public key file that can serve on the new host. Set the matching public key as the `INDEXNOW_KEY` Actions variable after the HTTPS and redirect checks pass. The Pages job checks its deploy URL against `site/CNAME`. The submission script checks the public sitemap, key, and changed page contents before sending a batch. [IndexNow protocol](https://www.indexnow.org/documentation)

For a manual preview, use the same state file on each run.

```sh
curl -fsS "https://wefti.dev/$INDEXNOW_KEY.txt" | cmp - "site/$INDEXNOW_KEY.txt"
python3 scripts/submit-indexnow.py --dry-run --state /tmp/wefti-indexnow.json
```

To submit manually, use `--verify-live` in place of `--dry-run`. Use one sender per state file. The Pages workflow serializes deploys and caches the most recent acknowledged state per hostname. A cache miss starts with the complete sitemap. The endpoint acknowledges delivery with HTTP 200 or 202. Check indexing in the webmaster tools.

## Roll back if public checks fail

1. Remove the `INDEXNOW_KEY` Actions variable to stop automatic submissions.
2. Restore the last known good Pages deployment and its matching domain setting. Restore the saved DNS and redirect records. Retain the verification TXT records while DNS caches expire.
3. Check the project homepage, each installer, the sitemap, and a nested 404 at the former address. Restore the organization site handoff if it changed.
4. Record the failing response and the restored deployment commit. Keep the original redirect map for the next attempt.
