# Changelog

This page is generated from the root [`CHANGELOG.md`](https://github.com/fastcrw/crw/blob/main/CHANGELOG.md), which is maintained by release-please during releases.

:::note
The source of truth is the repository root changelog. Do not edit this docs page manually.
:::

All notable changes to CRW are documented here.

## [0.62.3](https://github.com/fastcrw/crw/compare/v0.62.2...v0.62.3) (2027-01-02)


### Bug Fixes

* **batch:** do not count an unanswered question as a delivered page ([43b922b](https://github.com/fastcrw/crw/commit/43b922bfefbf2d147d9860af47f9c1b849fd5732))
* **mcp:** say what to do when a call is refused ([e2c83ed](https://github.com/fastcrw/crw/commit/e2c83edd6b4152b596c7f712575b64f255e8aa06))
* **scrape:** answer a question on a page whose render was cut short ([a4b561d](https://github.com/fastcrw/crw/commit/a4b561d9f2a95c1d110257c18bf1f1ea504dc2c5))

## [0.62.2](https://github.com/fastcrw/crw/compare/v0.62.1...v0.62.2) (2027-01-01)


### Bug Fixes

* **extract:** clean pages the streaming cleaner refuses ([bcb60b6](https://github.com/fastcrw/crw/commit/bcb60b67d3a45ebab2634086b0273cbefba9d6a3))
* **extract:** resolve links against the page's base href ([51c23d6](https://github.com/fastcrw/crw/commit/51c23d6f7ec0e908cbc372cde1d24137d952bb1c))
* **mcp:** send a User-Agent on every API call ([73874c6](https://github.com/fastcrw/crw/commit/73874c66f53b47b4689262bf3aac9368ed930108))
* **sdk:** name the rejected fields in the error message ([0b761a7](https://github.com/fastcrw/crw/commit/0b761a73ff45a89f01f10b40f9939975ac221e9c))

## [0.62.1](https://github.com/fastcrw/crw/compare/v0.62.0...v0.62.1) (2026-12-31)


### Bug Fixes

* **browse:** apply the destination check to child targets ([7ce1a22](https://github.com/fastcrw/crw/commit/7ce1a22eef338f17b916536e63a1e87e432956e9))
* **config:** keep proxy credentials on user-chosen endpoints ([fa140b7](https://github.com/fastcrw/crw/commit/fa140b79903d9e722f45e8351ec887df01ac0c78))
* **config:** take client endpoint and keys from user settings ([df18423](https://github.com/fastcrw/crw/commit/df1842368e5a64da243ac09c918d519ec038ade5))
* encode research ids and protect credentials and keys ([72d57eb](https://github.com/fastcrw/crw/commit/72d57ebadb8c86e2393431dd711802264ede27bf))
* **map:** list the start URL once when it ends with a slash ([2dce940](https://github.com/fastcrw/crw/commit/2dce940d5c18862b769296bd548faffe96f6b897))
* **server:** apply require_byok_header on every LLM route ([210855b](https://github.com/fastcrw/crw/commit/210855b53816da5aa0271cd77b8c8235863a077f))
* **server:** ignore x-crw headers unless the front end is trusted ([dabcfe5](https://github.com/fastcrw/crw/commit/dabcfe5e953a37b37066645f437fcc5bf1d5e886))

## [0.62.0](https://github.com/fastcrw/crw/compare/v0.61.4...v0.62.0) (2026-12-31)


### Features

* **search:** load more than one phishing blocklist ([#944](https://github.com/fastcrw/crw/issues/944)) ([ae274a2](https://github.com/fastcrw/crw/commit/ae274a29d27d1636bc34a05cadcb58cd568f382e))


### Bug Fixes

* **search:** refresh each blocklist in its own loop ([afd619f](https://github.com/fastcrw/crw/commit/afd619fd3e79bec0f2e6aa690276fa433047d945))

## [0.61.4](https://github.com/fastcrw/crw/compare/v0.61.3...v0.61.4) (2026-12-30)


### Bug Fixes

* **crawl:** honor [crawler] default_max_depth and default_max_pages ([0fd63eb](https://github.com/fastcrw/crw/commit/0fd63eb59de0d9f6e1da7a1d786b9df1dec52d6f)), refs [#948](https://github.com/fastcrw/crw/issues/948)
* **extract:** keep hard-wrapped source on one line in plainText ([2e7473d](https://github.com/fastcrw/crw/commit/2e7473de890b44431431f4f7768f658197ed9823))
* **extract:** separate block elements, br and table cells in plainText output ([a0886a5](https://github.com/fastcrw/crw/commit/a0886a581712a541dce25d14da75f88bec5f040a))
* **extract:** separate block elements, br and table cells in plainText output ([8841a66](https://github.com/fastcrw/crw/commit/8841a668c2098f4382e82109dcca1d270e8ff6fa))

## [0.61.3](https://github.com/fastcrw/crw/compare/v0.61.2...v0.61.3) (2026-12-29)


### Bug Fixes

* **pdf:** give the PDF sandbox 640 MiB so drawing-heavy files parse ([cae749a](https://github.com/fastcrw/crw/commit/cae749abbf62d7e85926fb6c4deaa8c47eb422ce))

## [0.61.2](https://github.com/fastcrw/crw/compare/v0.61.1...v0.61.2) (2026-12-28)


### Bug Fixes

* **antibot:** report a press-and-hold captcha page as blocked ([743b78c](https://github.com/fastcrw/crw/commit/743b78cd511d441d9e7135ddcba825bf8af4ec24))

## [0.61.1](https://github.com/fastcrw/crw/compare/v0.61.0...v0.61.1) (2026-12-27)


### Bug Fixes

* **antibot:** keep a challenge page with an error status blocked ([d544881](https://github.com/fastcrw/crw/commit/d544881fcd615adcb9dd1d742326ce21a8bc0423))
* **antibot:** stop flagging real pages that embed a challenged fragment ([5cf29b9](https://github.com/fastcrw/crw/commit/5cf29b99010cc2da3461130ea10cfe4aa4186e00))
* **cdp:** send no Chrome client hints for other Chromium browsers ([f52fe81](https://github.com/fastcrw/crw/commit/f52fe81dcf652a2a8016bcf97401dbea62fdf8dd))
* **cloak:** refuse a challenge page that comes with an error status ([bd0ad2f](https://github.com/fastcrw/crw/commit/bd0ad2f9f84b478f8d8f48e08b73c3766b1b3e96))
* **extract:** refuse a schema that cannot carry basis at submit ([702472e](https://github.com/fastcrw/crw/commit/702472e95f55400f888d9cbf31278c773f40f39e))
* **renderer:** send client hints that match an overridden Chrome UA ([77f3772](https://github.com/fastcrw/crw/commit/77f3772b030d60e9b30c8ce516bf79b92f885b44))
* **renderer:** skip client hints for a malformed Chrome version ([d0f7a87](https://github.com/fastcrw/crw/commit/d0f7a87883b3a59010496d928beaf655847b7e1b))
* **scrape:** give network body reads their own timeout ([05c6f97](https://github.com/fastcrw/crw/commit/05c6f977bd3660e035fd82f15aee22ac4f0ca50c))

## [0.61.0](https://github.com/fastcrw/crw/compare/v0.60.1...v0.61.0) (2026-12-23)


### Features

* **extract:** CSS rule parse format and linksWithText ([f8c17e0](https://github.com/fastcrw/crw/commit/f8c17e08f399c1de67de9ecd373107cff67377c5))
* **scrape:** add dismissCookies to reject cookie banners ([d5ecc16](https://github.com/fastcrw/crw/commit/d5ecc16e54fc6386ba3dce2c155d7e8724064c92))
* **scrape:** add the question format ([94e6cfa](https://github.com/fastcrw/crw/commit/94e6cfa64f03d95d0dde40ac9cda990e02ff65a7))
* **scrape:** markdown link/image switches and headings format ([a65dcf4](https://github.com/fastcrw/crw/commit/a65dcf4da423958149ac8e212dfcc026a6812070))


### Bug Fixes

* **extract:** parse PDFs that pass the size cap only for their pictures ([01ad4f9](https://github.com/fastcrw/crw/commit/01ad4f9d6e4f76935c9a6d32d76bfc6e2a3d9d5a))
* **renderer:** wait out a Chrome that briefly ignores CDP ([2095c6d](https://github.com/fastcrw/crw/commit/2095c6d1ac8e579d86c895d261a4b43b203cc674))
* **search:** load the phishing list from its new split files ([7d0a392](https://github.com/fastcrw/crw/commit/7d0a3926925cbec74ad30f1b2fafb012d583afde))

## [0.60.1](https://github.com/fastcrw/crw/compare/v0.60.0...v0.60.1) (2026-12-20)


### Bug Fixes

* **api:** generate the OpenAPI 3.0 spec from the 3.1 spec ([59ec030](https://github.com/fastcrw/crw/commit/59ec0308f2e3571cc9a2f3b1b764b6ccc5df013c)), closes [#915](https://github.com/fastcrw/crw/issues/915)
* **deps:** clear RustSec advisories and check them daily ([68b586b](https://github.com/fastcrw/crw/commit/68b586b056372f1ce8e801948e973f1fc63e714e)), closes [#915](https://github.com/fastcrw/crw/issues/915)

## [0.60.0](https://github.com/fastcrw/crw/compare/v0.59.0...v0.60.0) (2026-12-19)


### Features

* sign HTTP scrapes with Web Bot Auth ([53ce73c](https://github.com/fastcrw/crw/commit/53ce73c23ed3caf1d23eaddce953e58a2a0bb918))

## [0.59.0](https://github.com/fastcrw/crw/compare/v0.58.0...v0.59.0) (2026-12-18)


### Features

* **extract:** add emails and phoneNumbers scrape formats ([ebc36db](https://github.com/fastcrw/crw/commit/ebc36db980d4eb7273c344a4c65958db6755b50c))
* **scrape:** add screenshot selector, format and quality options ([aef702b](https://github.com/fastcrw/crw/commit/aef702b70e8d7aca1cfc7186365cd9058da441b9))
* **search:** absolute date range on /v1/search ([2c01211](https://github.com/fastcrw/crw/commit/2c0121160d1cb3f547f86e706735a8ddf38d916d))

## [0.58.0](https://github.com/fastcrw/crw/compare/v0.57.0...v0.58.0) (2026-12-17)


### Features

* **scrape:** add a network format that returns matched responses ([9ef077b](https://github.com/fastcrw/crw/commit/9ef077b08769c59e78c74b5940e383825b8c2385))

## [0.57.0](https://github.com/fastcrw/crw/compare/v0.56.3...v0.57.0) (2026-12-17)


### Features

* **extract:** return JSON-LD and alternate links in page metadata ([4e68e59](https://github.com/fastcrw/crw/commit/4e68e59ada77ba4d45dca4a9d7f35e2b791554df))


### Bug Fixes

* **cli:** show the OS reason when the configured API is unreachable ([1fd11a3](https://github.com/fastcrw/crw/commit/1fd11a361b9339e1c05709d56bddf724942e0ebf))
* **scrape:** report a connection closed on every tier, not a timeout ([66ff1e8](https://github.com/fastcrw/crw/commit/66ff1e8d7ec227853acabb48c717e37ab47d374a))

## [0.56.3](https://github.com/fastcrw/crw/compare/v0.56.2...v0.56.3) (2026-12-15)


### Bug Fixes

* **extract:** write source-file viewers as one fenced code block ([06e3eab](https://github.com/fastcrw/crw/commit/06e3eab7386bcffeaf7ef48af4aba97803ac4331))

## [0.56.2](https://github.com/fastcrw/crw/compare/v0.56.1...v0.56.2) (2026-12-14)


### Bug Fixes

* **crawl:** refuse batch and crawl pages that redirected to a listed host ([38e2fed](https://github.com/fastcrw/crw/commit/38e2fed02c532db715e8a021fe82c8d2ede02dde))

## [0.56.1](https://github.com/fastcrw/crw/compare/v0.56.0...v0.56.1) (2026-12-13)


### Bug Fixes

* **crawl:** answer an Imperva block page seen on the escalation as a block ([0f4b879](https://github.com/fastcrw/crw/commit/0f4b8790e57824bd45e26d4d43475e527bc84a4f))
* **crawl:** trust the renderer vendorBlock verdict for an empty truncated render ([4589bc9](https://github.com/fastcrw/crw/commit/4589bc96b6eab1f07a4cd6cb084210d741efd5cb))
* **extract:** drop inert template elements from cleaned HTML ([91a57b0](https://github.com/fastcrw/crw/commit/91a57b0da29635ff658a2ee810ca143f2b884b0e))
* **renderer:** redirect loops are a 422 and Imperva stubs are a block ([49402e7](https://github.com/fastcrw/crw/commit/49402e7c17b8b6aa6573f85bca55b81069da0e5f))

## [0.56.0](https://github.com/fastcrw/crw/compare/v0.55.4...v0.56.0) (2026-12-13)


### Features

* **search:** accept paths, wildcards and suffixes in domain filters ([eb70d7b](https://github.com/fastcrw/crw/commit/eb70d7b4079175d3158118208f87efd3503536b2))


### Bug Fixes

* **extract:** drop skip-navigation links under onlyMainContent ([79216c6](https://github.com/fastcrw/crw/commit/79216c6323581475965b3ec5fbb4bbf5d1a180df))

## [0.55.4](https://github.com/fastcrw/crw/compare/v0.55.3...v0.55.4) (2026-12-12)


### Bug Fixes

* **crawl:** answer an empty origin as no content, not a timeout ([4017c18](https://github.com/fastcrw/crw/commit/4017c18f1d80b6c814bb895df5ad8e2dbca49f42))

## [0.55.3](https://github.com/fastcrw/crw/compare/v0.55.2...v0.55.3) (2026-12-12)


### Bug Fixes

* **renderer:** enable the windows-sys feature CreateJobObjectW needs ([40a496d](https://github.com/fastcrw/crw/commit/40a496de107d9a98931bc2fe645f147be92a3890))

## [0.55.2](https://github.com/fastcrw/crw/compare/v0.55.1...v0.55.2) (2026-12-12)


### Bug Fixes

* **mcp:** say that crw_get_data returns null data when nothing matches ([47e6703](https://github.com/fastcrw/crw/commit/47e67031c9c08d9b9b58dac6c7dc498b86443ed6))

## [0.55.1](https://github.com/fastcrw/crw/compare/v0.55.0...v0.55.1) (2026-12-11)


### Bug Fixes

* **connectors:** treat an upstream 204 as an empty answer ([1e61e00](https://github.com/fastcrw/crw/commit/1e61e00af174e5ffd9c0710dd1b85d1988fb00f7))
* **crawl:** report a wall status on a settled empty render, not a timeout ([564a8c5](https://github.com/fastcrw/crw/commit/564a8c528f80b2a4564d50ac7b6b08bb355c0844))
* **extract:** write card links as one markdown link ([ebe495f](https://github.com/fastcrw/crw/commit/ebe495fb96463f319fa611ef8198a19e03a4cbb2))
* **renderer:** let selector-less pages leave the readiness poll ([39aaaf8](https://github.com/fastcrw/crw/commit/39aaaf8d40ea117aec56e7ce27f52f5b64d5dd49))

## [0.55.0](https://github.com/fastcrw/crw/compare/v0.54.1...v0.55.0) (2026-12-08)


### Features

* advertise summary format in crw_scrape ([b436c46](https://github.com/fastcrw/crw/commit/b436c468519d33818511738403fc50010fb42fd5)), closes [#842](https://github.com/fastcrw/crw/issues/842)


### Bug Fixes

* **core:** keep redirect DNS lookups off the async workers ([79eabb0](https://github.com/fastcrw/crw/commit/79eabb0c5036395bcad7da1a79d8d01d31655ac2))
* **crawl:** retry past LightPanda only when its render added text ([5b676e2](https://github.com/fastcrw/crw/commit/5b676e26bb3c2732aea5996caaf7a13570dceb85))
* **crawl:** try the tier above LightPanda when its escalation loses ([544f4e6](https://github.com/fastcrw/crw/commit/544f4e6ea699e68fdeaca46915fab2b5738fd92f))
* **extract:** drop &lt;link&gt; tags before markdown conversion ([d8d0056](https://github.com/fastcrw/crw/commit/d8d005643e3cae19f3ad840d18719fe81f435f7b))
* **extract:** keep the blank line after a nested list ([749318c](https://github.com/fastcrw/crw/commit/749318c40fb7b04c43c8d1e7c7e80e39c4b2208c))
* **map:** keep the requested URL as base on a cross-origin redirect ([2894948](https://github.com/fastcrw/crw/commit/2894948419b6f19563f15059556cc034b66e2557))
* **map:** resolve links against the page's final URL ([d9a6dd6](https://github.com/fastcrw/crw/commit/d9a6dd6af022e1bf9fbbee382f6bf99c0e987798))
* **renderer:** give a busy page's DOM read the time the request has ([ab8b8a0](https://github.com/fastcrw/crw/commit/ab8b8a037000f4351ca3871def442e55a2960513))


### Performance

* **renderer:** give LightPanda 4000 ms in the docker config ([747bf13](https://github.com/fastcrw/crw/commit/747bf13835c76935876d48bf29d868df6dcb952c))

## [0.54.1](https://github.com/fastcrw/crw/compare/v0.54.0...v0.54.1) (2026-12-06)


### Bug Fixes

* **extract:** survive deeply nested pages and drop NUL characters ([9c5ff6c](https://github.com/fastcrw/crw/commit/9c5ff6c1edeb572116be3b243df905379b0a88af))

## [0.54.0](https://github.com/fastcrw/crw/compare/v0.53.1...v0.54.0) (2026-12-06)


### Features

* **scrape:** record the renderer attempt chain on /v1/scrape ([bbb7114](https://github.com/fastcrw/crw/commit/bbb7114125bdea49bd131713b9b1956647f2d3af))

## [0.53.1](https://github.com/fastcrw/crw/compare/v0.53.0...v0.53.1) (2026-12-05)


### Bug Fixes

* **browse:** keep CDP endpoint credentials out of log lines ([c415b20](https://github.com/fastcrw/crw/commit/c415b20fb5d8628691dce866248385276a0d4d30))
* **crawl:** report the automated-traffic CAPTCHA page as a block ([076a933](https://github.com/fastcrw/crw/commit/076a9331114a2943a66e6011602dce8e8331c22c))
* **extract:** keep CivicPlus page content under onlyMainContent ([21e978b](https://github.com/fastcrw/crw/commit/21e978bfdc31d8e65abc1899b1ba23e775a22cd3))
* **extract:** resolve relative link and image URLs in markdown ([6ce4891](https://github.com/fastcrw/crw/commit/6ce4891f1c10d84a2e8f33caa54ffb9a976121be))

## [0.53.0](https://github.com/fastcrw/crw/compare/v0.52.0...v0.53.0) (2026-12-04)


### Features

* **renderer:** block third-party trackers with the EasyPrivacy list ([eaa56d3](https://github.com/fastcrw/crw/commit/eaa56d32fbd4949d85845f6b401aeef170ba386c))


### Bug Fixes

* **extract:** never resolve a caller schema's $ref over the network or disk ([46c251a](https://github.com/fastcrw/crw/commit/46c251a2fc05c12f1c3a69abc6adb90d0c999809))
* **extract:** refuse an invalid jsonSchema before the model call ([992ee04](https://github.com/fastcrw/crw/commit/992ee04327619fb1f4fa0fab49cf301ba27550b0))
* **extract:** upgrade pdf-inspector 1.17.0 to 1.27.2 ([194db13](https://github.com/fastcrw/crw/commit/194db13317899515f244c85024d90b006ddb997a))
* **renderer:** block monitoring, consent and overlay vendor hosts ([683568c](https://github.com/fastcrw/crw/commit/683568cc6505d7a3cdd234e4b7870fe362b3743f))
* **renderer:** leave personalization and A/B testing hosts to the page ([3ed981d](https://github.com/fastcrw/crw/commit/3ed981df845f39507ebcaf8a14c861fac3632d90))

## [0.52.0](https://github.com/fastcrw/crw/compare/v0.51.0...v0.52.0) (2026-12-04)


### Features

* **parse:** read Word, Excel, PowerPoint, OpenDocument, RTF and EPUB files ([fcb67f8](https://github.com/fastcrw/crw/commit/fcb67f8216bf39c86001dd1fb808c7cae033fc4c))
* **search:** honour includeDomains and excludeDomains ([b85e8fa](https://github.com/fastcrw/crw/commit/b85e8fa66675f1369cab9e719c5fd044822b6fd8))

## [0.51.0](https://github.com/fastcrw/crw/compare/v0.50.1...v0.51.0) (2026-12-03)


### Features

* **cli:** save each crawled page to a file with crw crawl --out ([8b76a32](https://github.com/fastcrw/crw/commit/8b76a321922fc8caf186d66a31a0c81e14c64dd8))

## [0.50.1](https://github.com/fastcrw/crw/compare/v0.50.0...v0.50.1) (2026-12-02)


### Bug Fixes

* **extract:** keep a linked page body beside a generic .content widget ([da11e54](https://github.com/fastcrw/crw/commit/da11e54df5143dc7b6c40b8c4d0b30cace526ed8))

## [0.50.0](https://github.com/fastcrw/crw/compare/v0.49.5...v0.50.0) (2026-12-02)


### Features

* **cli:** sign in to Cloud from crw setup through the browser ([0931389](https://github.com/fastcrw/crw/commit/0931389c9e5dbb122619f56336644a4dfbdbf574))
* **search:** screen results for phishing hosts and risky content ([dbb768c](https://github.com/fastcrw/crw/commit/dbb768cd2c96c8bcdd58fef7f5299a7105133823))


### Bug Fixes

* **cli:** keep a fresh sign-in on a validation blip and tidy edge cases ([72a994f](https://github.com/fastcrw/crw/commit/72a994fbb89fc6b5100281619ac53c6ac447212e))
* **search:** harden the safety list loader and heuristics ([9f1722d](https://github.com/fastcrw/crw/commit/9f1722db19bffea983ff17ba6d8d84cd66822495))
* **search:** narrow agent_instruction and accept a real list shrink ([db00bc5](https://github.com/fastcrw/crw/commit/db00bc5d8773ebbade4cf622fced481475f7c7ad))

## [0.49.5](https://github.com/fastcrw/crw/compare/v0.49.4...v0.49.5) (2026-11-30)


### Bug Fixes

* **cli:** keep the saved search backend and stop guessing port 8080 ([ff798a2](https://github.com/fastcrw/crw/commit/ff798a2a95cd80568d7be92c7d4f4917136aaa37))

## [0.49.4](https://github.com/fastcrw/crw/compare/v0.49.3...v0.49.4) (2026-11-28)


### Bug Fixes

* **extract:** fence multi-line &lt;pre&gt; blocks without &lt;code&gt; ([39322e2](https://github.com/fastcrw/crw/commit/39322e250246d3cc33b8ca8db03459b4d5507a83))
* **extract:** keep htmd's path where a bare pre fence would break ([bd1bf0e](https://github.com/fastcrw/crw/commit/bd1bf0e3701732d3ba6702567b38a23c8014ee80))
* **renderer:** stop the clearance lock serialising renders of one host ([6975dfc](https://github.com/fastcrw/crw/commit/6975dfc190c9d88090db468b0ce3305b0d7d20a2))

## [0.49.3](https://github.com/fastcrw/crw/compare/v0.49.2...v0.49.3) (2026-11-27)


### Bug Fixes

* **renderer:** end the chrome_proxy arm with the caller's deadline ([bd4a270](https://github.com/fastcrw/crw/commit/bd4a270ff265898475730f26e8105d33a78da0e7))
* **renderer:** escalate a 409 and take only a 2xx from the impersonated hop ([f06f919](https://github.com/fastcrw/crw/commit/f06f91910a680f7a2abe4f4a315f6a6af7873d90))
* **renderer:** serve origins slower than the HTTP tier timeout ([535c9bb](https://github.com/fastcrw/crw/commit/535c9bb407a6b690981cf6ca1e1a3cee2bfdad66))
* **renderer:** snapshot a slow page before the deadline cancels it ([385d456](https://github.com/fastcrw/crw/commit/385d456fff3eeeb284ca88a08c85f3abbbee6627))
* **renderer:** take the impersonated hop's real 404 as the answer ([c8967cd](https://github.com/fastcrw/crw/commit/c8967cd9ec71d3dbe5ede9aaaeda166dc6bca2ee))
* **renderer:** wait longer for a slow origin when the deadline has room ([4912196](https://github.com/fastcrw/crw/commit/4912196985ab6e2885b0621ec2cc70c7e5e25812))

## [0.49.2](https://github.com/fastcrw/crw/compare/v0.49.1...v0.49.2) (2026-11-26)


### Bug Fixes

* **renderer:** give an octet-stream PDF attachment the body budget ([e17b908](https://github.com/fastcrw/crw/commit/e17b9086ddb4853b87b13aac95d68b23858969e3))

## [0.49.1](https://github.com/fastcrw/crw/compare/v0.49.0...v0.49.1) (2026-11-23)


### Bug Fixes

* **extract:** give a deadline-bound LLM call at least 10 s ([7955cd4](https://github.com/fastcrw/crw/commit/7955cd4eab4b8a3c697d8d7f6dc0798d408624dd))
* **extract:** give summary and answer LLM calls the request's time left ([9a6d9af](https://github.com/fastcrw/crw/commit/9a6d9af8c6c00ec7378322c8f8a83905c3f61d1f))
* **renderer:** keep residential open for a host until 4 failures after a recent win ([49bf581](https://github.com/fastcrw/crw/commit/49bf58181403148e039ce83ff31d2b582d165b07))

## [0.49.0](https://github.com/fastcrw/crw/compare/v0.48.0...v0.49.0) (2026-11-23)


### Features

* **renderer:** add a fast_ready switch for the lightpanda tier ([4512290](https://github.com/fastcrw/crw/commit/4512290bd1242481bb895c19e119e9778dafe192)), closes [#777](https://github.com/fastcrw/crw/issues/777)

## [0.48.0](https://github.com/fastcrw/crw/compare/v0.47.1...v0.48.0) (2026-11-21)


### Features

* **scrape:** run browser actions before reading the page ([bdaa499](https://github.com/fastcrw/crw/commit/bdaa499177f53456bd33469767a81dee4d1b04c4)), closes [#658](https://github.com/fastcrw/crw/issues/658)


### Bug Fixes

* **crawl:** answer a selector miss on a settled render as a miss, not a timeout ([50495da](https://github.com/fastcrw/crw/commit/50495da5f71f3d1039b37c7034b797230db61893))
* **extract:** let an explicit selector reach elements inside stripped chrome ([3c2d1f9](https://github.com/fastcrw/crw/commit/3c2d1f94c5a54f32a710580254a027c91bb40d42))
* **renderer:** log why a pool recycle retry failed ([bfe9274](https://github.com/fastcrw/crw/commit/bfe9274c364a91cfa1867265aa76667152fa74e0))
* **renderer:** retry a failed context create once before closing a slot ([fc4c3c2](https://github.com/fastcrw/crw/commit/fc4c3c28862f3e4cc0a0fb709f9b18546927276f))
* **renderer:** reuse one camoufox session per host ([7189b18](https://github.com/fastcrw/crw/commit/7189b1823d736fb4ef1029e544e41d9f6382d8ff))
* **scrape:** run actions on a budget-cut page and leave it idle ([cf3ce8c](https://github.com/fastcrw/crw/commit/cf3ce8cb351f20ba9f371624179182b9442559b8))

## [0.47.1](https://github.com/fastcrw/crw/compare/v0.47.0...v0.47.1) (2026-11-21)


### Bug Fixes

* **crawl:** detect a JSON dump through the converter's escapes ([c1244f1](https://github.com/fastcrw/crw/commit/c1244f17d5b7dfc8071163b04aa7f67d9ea2b851))
* **crawl:** escalate a JSON-dump body and let a readable render replace it ([b10d87f](https://github.com/fastcrw/crw/commit/b10d87f870ee3690f03cd42eef48d383df9dba08))
* **crawl:** tighten JSON-dump escalation per review ([5f132ef](https://github.com/fastcrw/crw/commit/5f132efe137069031c9445b42fb2895090a87ff2))
* **mcp:** state the configured default in maxLength descriptions ([a6e1367](https://github.com/fastcrw/crw/commit/a6e1367cd9f2322234faad25b6a055c8aea173ac))

## [0.47.0](https://github.com/fastcrw/crw/compare/v0.46.3...v0.47.0) (2026-11-20)


### Features

* **mcp:** configurable default maxLength for MCP tool results ([f242168](https://github.com/fastcrw/crw/commit/f2421688c202cc0c815c74a67e5c4ccba2b91654))
* **mcp:** opt-in hiding of the extract tools when no LLM is configured ([539ec54](https://github.com/fastcrw/crw/commit/539ec54c2d5f8132d10a6384180e5db92e2fd380))

## [0.46.3](https://github.com/fastcrw/crw/compare/v0.46.2...v0.46.3) (2026-11-18)


### Bug Fixes

* **enrich:** skip app-store listings when reading pages ([61d3673](https://github.com/fastcrw/crw/commit/61d3673ba2339ba7c1a29a4396aaa32808df985c))
* **renderer:** count every failed Cloudflare probe toward the host limit ([8b8c6e0](https://github.com/fastcrw/crw/commit/8b8c6e021327bdce97efa79b16714f8031512c6f))
* **renderer:** give a PDF behind a non-.pdf URL the body budget ([0f75770](https://github.com/fastcrw/crw/commit/0f757705a25a2d29002760d2b1a8afd617b76ab0))
* **renderer:** hold a host off the arm after its residential exit fails ([d3aebcb](https://github.com/fastcrw/crw/commit/d3aebcbd52fe467fda3bf0c3f08581fdb55cd3d7))
* **renderer:** hold a host only when its residential exit itself fails ([4dafc85](https://github.com/fastcrw/crw/commit/4dafc85420c5034f7f04180483ea887c8ad08547))
* **renderer:** keep the residential exit that served a host ([ffd092c](https://github.com/fastcrw/crw/commit/ffd092cadfce112bb94aadcbbc855a7971c7b01e))
* **renderer:** probe a Cloudflare host on its second challenge only ([d17df56](https://github.com/fastcrw/crw/commit/d17df568c239bd4c251b5c561ed64e58d4fb945c))
* **renderer:** remember hosts only the residential tier can serve ([834067e](https://github.com/fastcrw/crw/commit/834067e32015ab0e3a84bfe2c2b7d873351c1db7))

## [0.46.2](https://github.com/fastcrw/crw/compare/v0.46.1...v0.46.2) (2026-11-17)


### Bug Fixes

* **cli:** bound the setup MCP installer and find npx on Windows ([76ae937](https://github.com/fastcrw/crw/commit/76ae937b789bc83b9f8f12fb9f6e82000d1a48e5))

## [0.46.1](https://github.com/fastcrw/crw/compare/v0.46.0...v0.46.1) (2026-11-17)


### Bug Fixes

* **setup:** register MCP with detected agents on local non-interactive setup ([41a6bb9](https://github.com/fastcrw/crw/commit/41a6bb970e06439721853e26cfff94a96ab4ed9c))

## [0.46.0](https://github.com/fastcrw/crw/compare/v0.45.1...v0.46.0) (2026-11-16)


### Features

* **mcp:** advertise mode and maxCredits on crw_scrape in proxy mode ([f60d9d1](https://github.com/fastcrw/crw/commit/f60d9d1f263a8fbec570675541b90c8e2fe82671))


### Bug Fixes

* **renderer:** stop LightPanda aborting on a nav-budget hit ([403ad03](https://github.com/fastcrw/crw/commit/403ad038d2f48a471d7ab7523f3273c1b6a288ae))


### Performance

* **renderer:** skip LightPanda after Chrome hits a vendor wall ([56df890](https://github.com/fastcrw/crw/commit/56df890f308fe08ad351ff1eb2fd2db269e32e09))

## [0.45.1](https://github.com/fastcrw/crw/compare/v0.45.0...v0.45.1) (2026-11-16)


### Bug Fixes

* **deps:** bump rustls-webpki to distrust eMudhra intermediates ([0dc68c7](https://github.com/fastcrw/crw/commit/0dc68c715aa1173af5238c0507cc07a7234579ea))
* **mcp:** pass install and init their own flags without the subcommand ([d092246](https://github.com/fastcrw/crw/commit/d092246b6201e4bb2ed8325e60768bf56252816f))
* **security:** close SSRF paths in redirects, DNS, BYOP and BYOK ([d81ca79](https://github.com/fastcrw/crw/commit/d81ca79b7ef5d558ef8b43221e3afa94c1a7b25e))

## [0.45.0](https://github.com/fastcrw/crw/compare/v0.44.3...v0.45.0) (2026-11-15)


### Features

* **enrich:** read search snippets and pages in one extraction per step ([f409e61](https://github.com/fastcrw/crw/commit/f409e61a34b1206ce5d87cfa65966aa6aa099ec0))
* **server:** add /v1/enrich to fill table cells from the web ([5def44f](https://github.com/fastcrw/crw/commit/5def44f8f197fe1a730ec58ef5a0f3907267e339))


### Bug Fixes

* **extract:** ask for null, not a placeholder, on the first attempt ([aff095c](https://github.com/fastcrw/crw/commit/aff095cd575f8f109e8432bfe3f90e7243012f70))
* **extract:** keep the schema retry from inventing a missing value ([3cf5ea4](https://github.com/fastcrw/crw/commit/3cf5ea455594f79622cff85bc058c5f860e56233))
* **renderer:** reach LightPanda 1.x over a service name and pin 1.0.4 ([2c1462b](https://github.com/fastcrw/crw/commit/2c1462b06c3c1b18deceb97b6b1040def8d9a0a8))

## [0.44.3](https://github.com/fastcrw/crw/compare/v0.44.2...v0.44.3) (2026-11-15)


### Bug Fixes

* **extract:** name the field behind an anyOf schema error ([9b83a75](https://github.com/fastcrw/crw/commit/9b83a75ec12255f6bb4cd78bd836f413a0d6fc58))

## [0.44.2](https://github.com/fastcrw/crw/compare/v0.44.1...v0.44.2) (2026-11-14)


### Bug Fixes

* **antibot:** stop flagging loaded pages as blocked and catch more walls ([7e43a3e](https://github.com/fastcrw/crw/commit/7e43a3eb38d84d4fb3a65faeff6ad93bda1f65d0))
* **core:** let Camoufox follow Chrome when mode = "chrome" ([7fc7924](https://github.com/fastcrw/crw/commit/7fc792418a85175b516cc7bdd8486361c5d4db82))
* **extract:** judge captured JSON prose on the text a reader sees ([2261d65](https://github.com/fastcrw/crw/commit/2261d658c896732562f9c90cd325f81cfecaa83d))
* **extract:** keep only prose when building markdown from captured JSON ([2f3703a](https://github.com/fastcrw/crw/commit/2f3703a92f6632a2cca07d4b96fb0ca090d6bb2e))
* **mcp:** hide the data tools when the proxied API has no data sources ([efcfec0](https://github.com/fastcrw/crw/commit/efcfec0200792c1ccccb61500ed9f155abaf3320))
* **renderer:** drop the settle wait and keep the WebGL spoof ([71e72d2](https://github.com/fastcrw/crw/commit/71e72d2016aaeb23269eca775d1d142b11a3e9ed))
* **renderer:** honor waitFor in Camoufox and reread a page still loading ([e89f9d8](https://github.com/fastcrw/crw/commit/e89f9d8af8a659c0b91e8ea9b842f0b47150e2cb))
* **renderer:** keep the cloak reserve when camoufox follows chrome ([a4d1f50](https://github.com/fastcrw/crw/commit/a4d1f5063029304db71726a07a87f5958db7c331))
* **renderer:** keep the content gates on a 404 or 410 answer ([d27b34d](https://github.com/fastcrw/crw/commit/d27b34daef4646d758059070124a3ecbe67525e0))
* **renderer:** remove CDP and stealth-script automation tells ([177c0b5](https://github.com/fastcrw/crw/commit/177c0b576b8972fd4f431a490743ecb87dd308b3))
* **renderer:** retry a walled renderJs:false fetch through impersonated HTTP ([4fb0838](https://github.com/fastcrw/crw/commit/4fb0838f4faf99cf5f1b936a65e1a43c2c067682))
* **renderer:** skip the skeleton-fill wait with fast_ready ([a7ba382](https://github.com/fastcrw/crw/commit/a7ba382fd219662b7aa014721aea2c97897def69))
* **renderer:** take a 404 or 410 as the answer instead of escalating ([87e233c](https://github.com/fastcrw/crw/commit/87e233cddb4fea079eaf2846a51c6538547337eb))

## [0.44.1](https://github.com/fastcrw/crw/compare/v0.44.0...v0.44.1) (2026-11-12)


### Bug Fixes

* **renderer:** redirect to a non-HTTP scheme answers 422 not 502 ([18ac4c0](https://github.com/fastcrw/crw/commit/18ac4c057057c71d783835fe955303ea537819ac))

## [0.44.0](https://github.com/fastcrw/crw/compare/v0.43.2...v0.44.0) (2026-11-10)


### Features

* **sdk:** mode and maxCredits on scrape, with the auto and max docs ([4d45920](https://github.com/fastcrw/crw/commit/4d45920c498e0222d14dbb189fab11110dc06b59))

## [0.43.2](https://github.com/fastcrw/crw/compare/v0.43.1...v0.43.2) (2026-11-10)


### Bug Fixes

* **extract:** compact table padding and fence line-per-element code ([e65b893](https://github.com/fastcrw/crw/commit/e65b8932dde040bb57c9053f763d46a7cb676530))

## [0.43.1](https://github.com/fastcrw/crw/compare/v0.43.0...v0.43.1) (2026-11-09)


### Bug Fixes

* **mcp:** extract the Windows binary with the system bsdtar ([9d80b03](https://github.com/fastcrw/crw/commit/9d80b0399ed056f8e4c637561ff6d45c29286d24)), closes [#703](https://github.com/fastcrw/crw/issues/703)
* **renderer:** open the sized Chrome target as a new window ([08b82e5](https://github.com/fastcrw/crw/commit/08b82e528f45f7e2fcbaafc58d25ba54fa68fa52)), closes [#702](https://github.com/fastcrw/crw/issues/702)

## [0.43.0](https://github.com/fastcrw/crw/compare/v0.42.1...v0.43.0) (2026-11-08)


### Features

* **renderer:** one cloak budget and byte tally per scraped page ([3656c4a](https://github.com/fastcrw/crw/commit/3656c4a72c7e834898ce3dcfa4bb0fea9e75a718))


### Bug Fixes

* **renderer:** answer an over-cap origin body as 422 response_too_large ([486b0bf](https://github.com/fastcrw/crw/commit/486b0bf0a39d4c513612a01010d640c67e69c146))
* **renderer:** let a cleared page replace a kept wall regardless of size ([4feae45](https://github.com/fastcrw/crw/commit/4feae45b023214669e046e71cb3660ffab91673a))
* **renderer:** report a redirect to an unresolvable host as target_unreachable ([8adfee0](https://github.com/fastcrw/crw/commit/8adfee023d4f43fbcf889c0a56aafd84ec322ab9))

## [0.42.1](https://github.com/fastcrw/crw/compare/v0.42.0...v0.42.1) (2026-11-06)


### Bug Fixes

* **connectors:** give a source on the user's machine 60 s to answer ([3e3093b](https://github.com/fastcrw/crw/commit/3e3093ba2bdf1175b17c91a19eb0818b6e40d9b7))

## [0.42.0](https://github.com/fastcrw/crw/compare/v0.41.0...v0.42.0) (2026-11-06)


### Features

* **renderer:** opt-in gate and metered bytes for the cloak tier ([99f7ec8](https://github.com/fastcrw/crw/commit/99f7ec8ef8147199cedfff8c89702ea7b58311d9))


### Bug Fixes

* **connectors:** code throttling 503s as rate limits and fix wording ([b1ae223](https://github.com/fastcrw/crw/commit/b1ae223a725610ee9b510f1898bb0281c7cc1337))
* **extract:** drop blurred placeholder images in onlyMainContent ([0c8d0fd](https://github.com/fastcrw/crw/commit/0c8d0fdde1cd883b4fa1377b62c8c0b15451dee9))
* **extract:** drop markup hidden by an inline style in onlyMainContent ([b7dc889](https://github.com/fastcrw/crw/commit/b7dc889cfa1b977fa020537d464a40bd390a2fd5))
* **extract:** keep opaque tokens out of the captured-JSON fallback ([18bc8d2](https://github.com/fastcrw/crw/commit/18bc8d2ab902618ae12f01d3e82e91b64f373bf8))
* **extract:** match noise names on data-testid and treat wishlist as noise ([bf6f730](https://github.com/fastcrw/crw/commit/bf6f730f206a0b3db1845e022ca253973b111f4c))
* **extract:** remove listing facets, sort and page-size controls ([4df2226](https://github.com/fastcrw/crw/commit/4df2226e11c71c0a65ac7b40e35613a1d63545f8))
* **mcp:** accept --api-key=value and --api-url=value in install ([33cfe00](https://github.com/fastcrw/crw/commit/33cfe005fde8ddda8d981a12d93bb8ab5aeb5c6b))
* **mcp:** add --version and reject unknown install flags ([aa3b35e](https://github.com/fastcrw/crw/commit/aa3b35e81ebf2db023e85dd1f4e3d6e07b58ccf4))
* **mcp:** advertise plainText scrape output ([05a00b5](https://github.com/fastcrw/crw/commit/05a00b54152710530c0f56ed8d8b13e48ff59817))
* **renderer:** allow the opt-in bit's extra fetch_with_js argument ([634cd43](https://github.com/fastcrw/crw/commit/634cd432f6bf104e958b9064ee24f0b5894e4b8f))
* **renderer:** do not label a settled page as budget-truncated ([5513c11](https://github.com/fastcrw/crw/commit/5513c11a997cd5975053e6eb0740c2d9165d022b))
* **renderer:** give a slow PDF body the request deadline ([eb157c9](https://github.com/fastcrw/crw/commit/eb157c9d4148ea26f549f32e13dc3060756e4826))
* **renderer:** hand the selector poll over to the skeleton wait ([8eaf696](https://github.com/fastcrw/crw/commit/8eaf69612d90b94453f763258fb82deeb3b3d3a9))
* **renderer:** judge a cleared skeleton against the peak page text ([a92afcf](https://github.com/fastcrw/crw/commit/a92afcfd08c3f076b65b9957defb2138d73a9c1d))
* **renderer:** lay Chrome renders out in a tall desktop window ([2fa212a](https://github.com/fastcrw/crw/commit/2fa212a6c95a83fc49ff65df1bad95f3f4141343))
* **renderer:** let Chrome renders of Google pages past consent and the UA gate ([c1491fd](https://github.com/fastcrw/crw/commit/c1491fd36e0242f196e6a4a5b33fef2e08fecd14))
* **renderer:** wait for a skeleton grid before taking the snapshot ([898cc3c](https://github.com/fastcrw/crw/commit/898cc3c3d893e1ede341302a1cf405e49bfc6f0c))

## [0.41.0](https://github.com/fastcrw/crw/compare/v0.40.0...v0.41.0) (2026-11-04)


### Features

* **connectors:** send a header key stored as a JSON set ([4715199](https://github.com/fastcrw/crw/commit/47151992566d591355bc7189a1fd276ab9ff9ac6))
* **mcp:** add data source tools that can run sources locally ([72227ca](https://github.com/fastcrw/crw/commit/72227caf4c627655183955436849b17281e3406d))
* **sdk:** add data source methods to the TypeScript and Python SDKs ([c205ce6](https://github.com/fastcrw/crw/commit/c205ce6f13114a0e8d556655b8af180c898c6d6d))


### Bug Fixes

* **connectors:** call an API without data sources unavailable in find ([08150b9](https://github.com/fastcrw/crw/commit/08150b905e4bd250d5f3c0c6dc40dcc9906c4e1b))
* **connectors:** compare approvals like a call, keep SDK pings alive ([93a8704](https://github.com/fastcrw/crw/commit/93a87046fe7d05897b84f88efcb77114a4fca568))
* **connectors:** deliver usage counts before exit, document data tools ([03d2832](https://github.com/fastcrw/crw/commit/03d28329303a5193cbea20eb258907f59d76af7f))
* **connectors:** document the data tools, pin the manifest field by field ([6f5e10f](https://github.com/fastcrw/crw/commit/6f5e10f4dffe38aa04f8b7d1b15b9e915f3b284f))
* **connectors:** find the key on Windows and keep the saas copies in step ([92e27e5](https://github.com/fastcrw/crw/commit/92e27e56857ddd9c1b27baed25b39772312e7408))
* **connectors:** keep error codes on success:false, throttle failed rechecks ([e549c1a](https://github.com/fastcrw/crw/commit/e549c1a8f69be6e99a57ba6d6b1a17c6ae911e2c))
* **connectors:** let the 409 path fetch past a recent failure ([f78f175](https://github.com/fastcrw/crw/commit/f78f175b1e0823278ba55a3de01baa843d3a539a))
* **connectors:** let the server own the size cap on forwarded calls ([a9cf6cc](https://github.com/fastcrw/crw/commit/a9cf6cc313e589ad674ddf90f878061eec7d4c8e))
* **connectors:** make data sources workable from the crw-mcp install ([f699924](https://github.com/fastcrw/crw/commit/f699924ef4d48711599f68d594449c7174bf4400))
* **connectors:** match the cloud URL rules for pinned and dotted names ([42dc803](https://github.com/fastcrw/crw/commit/42dc803d5f88f65b322577317bd2ed83a3a639e4))
* **connectors:** never send the config key to a flag URL ([fb7721d](https://github.com/fastcrw/crw/commit/fb7721d9e2c5f662cc7227e3b3eff15f09266959))
* **connectors:** recheck the manifest for a newly added capability ([4d53ae6](https://github.com/fastcrw/crw/commit/4d53ae6ce052f8d9f722bfb85d7c70ed3e95a810))
* **connectors:** report a dropped forwarded answer as unreachable ([fa995da](https://github.com/fastcrw/crw/commit/fa995da4827c461bff7affeeeac5becaac1839b3))
* **connectors:** trim header values, expire the manifest across sleep ([65975a9](https://github.com/fastcrw/crw/commit/65975a959521e401680c042cbed61e232a9fe318))
* **crawl:** keep a browser render over a lightpanda shell unless worse ([ae9a78b](https://github.com/fastcrw/crw/commit/ae9a78bb77a9223b48255d9d5a3c9267cb38a92f))
* **extract:** keep links in markdown when include_tags narrows the page ([e104665](https://github.com/fastcrw/crw/commit/e1046653e3f5a95e5b835ddad998a194953f8e3a))
* **mcp:** crw_get_data says what it returns ([2ccc3d5](https://github.com/fastcrw/crw/commit/2ccc3d56b8ef88aba96f0cb89f28c002917530ed))
* **mcp:** describe the data tools instead of steering toward them ([151665c](https://github.com/fastcrw/crw/commit/151665cfd0fecba38e2878998f039a7183fa3f3c))
* **renderer:** wait for skeleton lists to fill before the snapshot ([7aa0b23](https://github.com/fastcrw/crw/commit/7aa0b23654162c75241920aeb13a152dd6faab92))

## [0.40.0](https://github.com/fastcrw/crw/compare/v0.39.1...v0.40.0) (2026-11-03)


### Features

* **map:** scope results to the seed path with filterByPath ([e6ef1b9](https://github.com/fastcrw/crw/commit/e6ef1b938902b7e0f5d4b7c08392004f9bb55190))
* **mcp:** cut truncated content on block boundaries and add startIndex ([884eb6f](https://github.com/fastcrw/crw/commit/884eb6f40e65392c061d84ed2f7643543fc82d92))


### Bug Fixes

* **extract:** drop schema-rejected nulls instead of retrying ([2fc6e76](https://github.com/fastcrw/crw/commit/2fc6e767a694bdf8e2523877f98710614c03420c))
* **extract:** trim metadata attribute values ([4c10bd7](https://github.com/fastcrw/crw/commit/4c10bd7e611d784fb60b2e4d6bc5eea59df9ed3d))
* **map:** judge sitemap richness before the path scope ([db8b90b](https://github.com/fastcrw/crw/commit/db8b90ba36280d44a14a85de254760b4ad7cbae3))
* **mcp:** describe tools instead of steering the model ([ac5344a](https://github.com/fastcrw/crw/commit/ac5344a1adc16924d69cb0c9cc8bf8a440efe8cf))

## [0.39.1](https://github.com/fastcrw/crw/compare/v0.39.0...v0.39.1) (2026-10-28)


### Bug Fixes

* **crawl:** report an empty truncated render on a wall as the wall ([6ffd008](https://github.com/fastcrw/crw/commit/6ffd008cda793b7bd6198f64f6398359490b1f58))
* **renderer:** do not rerun a hedge tier on an error it only repeats ([b8eee36](https://github.com/fastcrw/crw/commit/b8eee36169136a8c4bf04648060e7bfa46a5e3e2))
* **renderer:** guard each stealth script section on its own ([b28d6bd](https://github.com/fastcrw/crw/commit/b28d6bd1a73a302dbc99f9fb3d95ca70c60d28f7))
* **renderer:** log the cause of a failed response body read ([3d5c2f1](https://github.com/fastcrw/crw/commit/3d5c2f122769679be30efa1c291df58c355f04b1))

## [0.39.0](https://github.com/fastcrw/crw/compare/v0.38.0...v0.39.0) (2026-10-21)


### Features

* **renderer:** fresh impersonated session per hop attempt ([b4d226b](https://github.com/fastcrw/crw/commit/b4d226ba29ecddc94ec841fda070fefdd1233b2c))


### Bug Fixes

* **deps:** build with rmcp 3.5 ServerConfig, keep pdf-inspector 1.17 ([4ce178f](https://github.com/fastcrw/crw/commit/4ce178f6727ea89c824abf1c1ad6e30f95ce7c75))
* **renderer:** check the key_share entry in the preset sentinel ([48864af](https://github.com/fastcrw/crw/commit/48864affbcc7433d0bfd6e967be7bfe1dd1a1809))

## [0.38.0](https://github.com/fastcrw/crw/compare/v0.37.2...v0.38.0) (2026-10-17)


### Features

* **extract:** configurable LLM timeout for JSON extraction ([fa65e80](https://github.com/fastcrw/crw/commit/fa65e804223fc648067cee79f62047f31f10be10))
* **renderer:** configurable residential proxy username format ([808f654](https://github.com/fastcrw/crw/commit/808f6540af69cc26445d4e3a5e5cf8501947d39c))


### Bug Fixes

* **batch:** keep a refused .pdf page in batch, as /v1/scrape does ([14ea8a7](https://github.com/fastcrw/crw/commit/14ea8a708ef9cf3ecb294c58ec30e0ef6c7b7f44))
* **ci:** authenticate the legacy image mirror with a PAT ([55c2056](https://github.com/fastcrw/crw/commit/55c2056b85339675ea97eb67d4f4b4aa99b4a5af))
* **config:** honour extraction.only_main_content as the request default ([53a6baf](https://github.com/fastcrw/crw/commit/53a6baf2ad51113f69f5e9718ad8c4c53113d383)), closes [#614](https://github.com/fastcrw/crw/issues/614)
* **core:** log target URLs as origin plus a keyed tag ([a0ef20b](https://github.com/fastcrw/crw/commit/a0ef20bfd44daa83f0e5728a9e54c5f18b7db333))
* **crawl:** record a wall no renderer tier could clear as a failed page ([f18a3cb](https://github.com/fastcrw/crw/commit/f18a3cba77c8884f47c71d310c052d86983fafe6))
* **crawl:** report the real timeout and stop crawling binary assets ([df29f00](https://github.com/fastcrw/crw/commit/df29f0000a5fff3234ce77394ae1fd376bed5c5b))
* **crawl:** stop logging a renderer verdict as an anti-bot wall ([e173c0c](https://github.com/fastcrw/crw/commit/e173c0c12b1148007bdc2fef0bf140298fb10c39))
* **extract:** current Anthropic models as defaults, parse thinking blocks ([5590aad](https://github.com/fastcrw/crw/commit/5590aad5649b3593d7dffb6950db86ef494ccd58))
* **map:** read no links or sitemap entries from a carried wall ([7d124b8](https://github.com/fastcrw/crw/commit/7d124b80dbfae5e3ece68557b1a50491cf283ee5))
* **mcp:** keep structural and parked pages as data, like the CLI ([f6a80bb](https://github.com/fastcrw/crw/commit/f6a80bb288c1b954e9bfb8fef3aeddf8e4703c36))
* **mcp:** read only a scrape's failure envelope as a tool error ([939ba77](https://github.com/fastcrw/crw/commit/939ba778395d3a7c2b7140b156dc10a5d1a9a589))
* **renderer:** a ladder that never reached the wall keeps its error ([5a12321](https://github.com/fastcrw/crw/commit/5a12321fa9b9562fc5df8fc084c8ced37c343530))
* **renderer:** give the PDF gate an honest verdict and keep /v1 as main ([4624c9e](https://github.com/fastcrw/crw/commit/4624c9e5df09eb88f91b1540bfd64bfa7c8c42d1))
* **renderer:** launch headless Chrome with --use-mock-keychain ([f12e95b](https://github.com/fastcrw/crw/commit/f12e95b1de12cea38bbcbba1eab6f2903f1641f3))
* **renderer:** skip a body tag inside head scripts when measuring body text ([baacc11](https://github.com/fastcrw/crw/commit/baacc112bb1a9d1dac5ff2b797254f93a78da826)), closes [#605](https://github.com/fastcrw/crw/issues/605)
* **renderer:** stop closing Web Worker targets mid-render ([3622b86](https://github.com/fastcrw/crw/commit/3622b86f1a56ef5d74e573e2834c6922932f8013))
* **renderer:** stop reporting an anti-bot wall as a gateway failure ([ba8610c](https://github.com/fastcrw/crw/commit/ba8610cfc3cedf35328b3e222b454383556b71cc))
* **renderer:** stop sending failed PDF fetches to browser tiers ([4bf631d](https://github.com/fastcrw/crw/commit/4bf631db211e604dce576cf1a969977bf16b2e95))
* **renderer:** stop sending LightPanda a Mozilla-stripped user agent ([4f5c6c0](https://github.com/fastcrw/crw/commit/4f5c6c0a64ff7f6c9be770fa0b37caa98d45b3ae))
* **renderer:** treat a .pdf hard-block status as an unclearable wall ([30622db](https://github.com/fastcrw/crw/commit/30622dbd12b83e20293b383fb508b46917aba18b))
* **scrape:** carry the block verdict correctly on every surface ([7f154b2](https://github.com/fastcrw/crw/commit/7f154b26bae8d23a81af0eda30582a222d9746d7))
* **scrape:** never accept or re-run an escalation over a condemned wall ([8caac65](https://github.com/fastcrw/crw/commit/8caac65b85e6fec004375ba56a6cdc8004e8e615))
* **scrape:** skip change tracking on a blocked page ([bb9c292](https://github.com/fastcrw/crw/commit/bb9c292134ca7a8afda7e8b302d63658af377f00))
* **scrape:** skip change tracking only on a wall no tier could clear ([60c19e3](https://github.com/fastcrw/crw/commit/60c19e376d3f4fa823d2d45fb59730fbf6e35d6e))
* **search:** drop enrichment bodies only for a wall no tier could clear ([31e6e26](https://github.com/fastcrw/crw/commit/31e6e268a795f65fa1dfa486e04091da803836cb))
* **server:** log every request with its route, status and error code ([a498ed7](https://github.com/fastcrw/crw/commit/a498ed7c2795ca596a7de4cc97edd7daa483387d))
* **v2:** keep a wall no renderer tier could clear unbilled on a 4xx ([834a9f1](https://github.com/fastcrw/crw/commit/834a9f1864e244408854c73408591b12d6f90e56))

## [0.37.2](https://github.com/fastcrw/crw/compare/v0.37.1...v0.37.2) (2026-09-30)


### Bug Fixes

* **mcp:** npm launcher falls back to api.github.com and honours proxies ([8a3360d](https://github.com/fastcrw/crw/commit/8a3360d07a3510fd770d833d2901f93abe0cdffd)), closes [#597](https://github.com/fastcrw/crw/issues/597)

## [0.37.1](https://github.com/fastcrw/crw/compare/v0.37.0...v0.37.1) (2026-09-30)


### Bug Fixes

* **renderer:** own the Chrome profile dir and reap the browser tree on Windows ([850bf3a](https://github.com/fastcrw/crw/commit/850bf3a5f34e94a99745834292f0ec0a7c329664)), closes [#594](https://github.com/fastcrw/crw/issues/594)

## [0.37.0](https://github.com/fastcrw/crw/compare/v0.36.0...v0.37.0) (2026-09-29)


### Features

* **mcp:** advertise maxAge on crw_scrape so callers can tune the fetch cache ([c34da2d](https://github.com/fastcrw/crw/commit/c34da2d6f97fcbb9f3b225ede4a687eb605e613a))
* **renderer:** reach the solver tier on hosts that block datacenter addresses ([63762e7](https://github.com/fastcrw/crw/commit/63762e724b115915316bda2fa4944a3ce185a443))
* **server:** expose and clear the per-host renderer preference learner ([8d50185](https://github.com/fastcrw/crw/commit/8d50185397c0aafd972ef1309288a4705bc6b14a))


### Bug Fixes

* **browse:** give script actions an object item schema ([9043cd7](https://github.com/fastcrw/crw/commit/9043cd76301d8ae64705abcbff2349a1dd7b762c)), closes [#578](https://github.com/fastcrw/crw/issues/578)
* **ci:** stop the release audit calling a healthy publish broken ([a0ac61e](https://github.com/fastcrw/crw/commit/a0ac61e43b7d620da334b0395a0e2c6002b83d8b))
* **crawl:** classify the current Cloudflare block page as cloudflare ([139a21d](https://github.com/fastcrw/crw/commit/139a21d6801a648ad1c554954b5ca95e8a350b79))
* **docs:** describe LightPanda as Zig-based, not Rust-based ([b9c1554](https://github.com/fastcrw/crw/commit/b9c15549380f89bff9068957e813e6e6d2bd360f))
* **mcp:** mode-gate maxAge to proxy mode after review ([ee87661](https://github.com/fastcrw/crw/commit/ee87661db5ee43020c8265b868a98041b47feaab))
* **release:** keep Cargo.lock in step with the workspace version ([311ee8b](https://github.com/fastcrw/crw/commit/311ee8b8d01cf20c9bf0938a35d1ac5c74f241b3))
* **release:** publish and link from the fastcrw GitHub org ([8de5ff3](https://github.com/fastcrw/crw/commit/8de5ff377e5fc0145f139d6757efce0d30b523a7))
* replace dead docs links and keep the legacy image updated ([ee1b1d8](https://github.com/fastcrw/crw/commit/ee1b1d85f125ed33b999f7ae5a75f66f61a39519))
* **search:** keep github and research results when sources is set ([f3a84f3](https://github.com/fastcrw/crw/commit/f3a84f3cd5a95b3a111d47e3263452d1a312b375))
* **v2:** accept object-form sources and categories in /v2/search ([c704f19](https://github.com/fastcrw/crw/commit/c704f19d2c7e790896eaec6614518b495be54293))
* **v2:** do not claim Firecrawl's DNS answer for any unreachable target ([54108c7](https://github.com/fastcrw/crw/commit/54108c736d11a707c4f653378a843b5f31039f34))
* **v2:** match Firecrawl's success semantics, final URL and error envelope ([5cfcb0e](https://github.com/fastcrw/crw/commit/5cfcb0ea8eb704e05f8448d660bb89c281e16e92))


### Performance

* **renderer:** extend the hydration gate to 500 ([a066f65](https://github.com/fastcrw/crw/commit/a066f655c0680d056e2964c51e9fbe35491706ec))
* **renderer:** stop spending the JS ladder on a 404 with nothing to hydrate ([fc18b2c](https://github.com/fastcrw/crw/commit/fc18b2cf6f610c50f251ad6686d4b99a660aebbe))

## [0.36.0](https://github.com/us/crw/compare/v0.35.1...v0.36.0) (2026-09-19)


### Features

* **scrape:** cache the fetch so a repeat scrape skips the network ([601d5f5](https://github.com/us/crw/commit/601d5f50382cd2f793562a822b675a0231be4f0c))


### Bug Fixes

* **crawl:** do not fail a job because robots.txt could not be read ([e8eea02](https://github.com/us/crw/commit/e8eea02a0339b52a19f8a0d04f252003f5408974))
* **crawl:** keep the last robots rule of a file that lands on the size cap ([1e41fb0](https://github.com/us/crw/commit/1e41fb081ab2ee8ddad530ad694b025854e2669e))
* **extract:** accumulate usage across legs, and report it on /v2/search ([6623dce](https://github.com/us/crw/commit/6623dce395bd72db53d9bf3f0592dfe16ee6eca0))
* **extract:** forward reasoning_effort from the structured builder ([dc161c1](https://github.com/us/crw/commit/dc161c1b4600ea175dea566a4a4c67e108faa99c))
* **extract:** stop corrupting markdown for non-HTML sources ([0ae7c40](https://github.com/us/crw/commit/0ae7c40251f042c1664d64a5c377dd306f56ffc1))
* **extract:** stop the rescue candidate from reintroducing page chrome ([8272600](https://github.com/us/crw/commit/8272600ec378ab388c14a16390bcc27bd63d153f))
* harden consolidated crawl reliability changes ([5691492](https://github.com/us/crw/commit/5691492669ec2e3a9fa7c35611b0b3a1b0efe23b))
* **mcp:** let CRW_LOCAL actually keep the run local ([abc05e2](https://github.com/us/crw/commit/abc05e297b4abf22ebe72f74f6a2cc5d7a9830b1)), closes [#557](https://github.com/us/crw/issues/557)
* preserve crawl and renderer reliability invariants ([65f385a](https://github.com/us/crw/commit/65f385a669aaa21605e0e043c6bb426f65b17d10))
* **renderer:** connect CDP over every resolved address, not just the first ([77c0c74](https://github.com/us/crw/commit/77c0c74decb96a444a9d5e416d0032cba2770273))
* **scrape:** scope the page cache per tenant ([e0a583b](https://github.com/us/crw/commit/e0a583b62a1ddb31da87983d92cfe0fa45bd3211))
* **sdk:** return the map sitemaps and keep local mode local ([76c59c0](https://github.com/us/crw/commit/76c59c08a0f6860840202addb9909eabf09cb307)), closes [#557](https://github.com/us/crw/issues/557)
* **v2:** carry llmUsage through to_v2_document ([85fe020](https://github.com/us/crw/commit/85fe020a478e7d256ced89a79bd523d43ee20e5f))

## [0.35.1](https://github.com/us/crw/compare/v0.35.0...v0.35.1) (2026-09-10)


### Bug Fixes

* **docker:** cross-compile BoringSSL for the arm64 image leg ([7d748e5](https://github.com/us/crw/commit/7d748e584aa0d76c83d2bc0230534bfbb055bea2))

## [0.35.0](https://github.com/us/crw/compare/v0.34.1...v0.35.0) (2026-09-10)


### Features

* **renderer:** impersonated-http tier with a real Chrome TLS fingerprint ([8a388ed](https://github.com/us/crw/commit/8a388ed83e0aca41370cc51d3ad1a179fc0d5218))


### Bug Fixes

* **release:** read the crate checksum from the sparse index ([ab43c40](https://github.com/us/crw/commit/ab43c40489f3edf446c8cbcd3c56b2c4a7fb9b23))

## [0.34.1](https://github.com/us/crw/compare/v0.34.0...v0.34.1) (2026-09-10)


### Bug Fixes

* **renderer:** report failures truthfully, scope breaker verdicts ([36f4a0a](https://github.com/us/crw/commit/36f4a0a7483ac78e9fd16beafcbd0ad25765618c))

## [0.34.0](https://github.com/us/crw/compare/v0.33.0...v0.34.0) (2026-09-08)


### Features

* **renderer:** align browser locale with the proxy exit country ([6155ac6](https://github.com/us/crw/commit/6155ac6e670a65f594270f7a39157df8c66644b6)), closes [#385](https://github.com/us/crw/issues/385)
* **renderer:** let camoufox wait out a JS challenge instead of reporting it ([86766d5](https://github.com/us/crw/commit/86766d5b329bdb2fa8af0f3d197dbae098ee9e6f))


### Bug Fixes

* **batch:** retain failed scrape results ([63b00af](https://github.com/us/crw/commit/63b00aff293ee86a17f104f0a237f63a89ad5e1b))
* keep internal URLs and proxy credentials out of error strings ([59f7a15](https://github.com/us/crw/commit/59f7a15ac0fc8baea7e1ec0af5708b358efb7a7a))
* **renderer:** escalate lightpanda to a tier the pool actually holds ([5c9f6cc](https://github.com/us/crw/commit/5c9f6cc1676a7162e84778861310ad78ba95ae30))
* **renderer:** give the chrome_proxy recovery arm time to finish ([595a3c5](https://github.com/us/crw/commit/595a3c53b008fc4bc2b03f38578b7a438b0fb582))
* **renderer:** keep the HTTP shell from resurrecting a refused wall ([c74bcf3](https://github.com/us/crw/commit/c74bcf365a72d77e025ddfcefd8640f822a1d5c2))
* **renderer:** poll the interstitial camoufox actually sees ([49a3eb9](https://github.com/us/crw/commit/49a3eb93e22626b86c98f4a5988c4094bc831614))
* **renderer:** report scrape outcomes truthfully ([294eb3d](https://github.com/us/crw/commit/294eb3d8a7cfb55026da493df9951b9d058a5968))
* **renderer:** stop camoufox polling out a page that already cleared ([800a30c](https://github.com/us/crw/commit/800a30c8f7c716e293dc64bc24664ddee44c93a6))
* **renderer:** stop shipping an unclearable wall as a success ([82a56f6](https://github.com/us/crw/commit/82a56f6bfa5f097bd046789a5db647eab2f8045e))
* **server:** make the retained batch failure legible on every surface ([15e9bb9](https://github.com/us/crw/commit/15e9bb9f3e26e41311071a4c632582d281d565a5))
* **v2:** report per-URL batch and crawl failures on the errors route ([c486731](https://github.com/us/crw/commit/c486731c52c509b6f9a7d356fef8c5b4d446c450))

## [0.33.0](https://github.com/us/crw/compare/v0.32.0...v0.33.0) (2026-09-02)


### Features

* enhance crawl error diagnostics and configurable headers ([93b4c11](https://github.com/us/crw/commit/93b4c117dd7dd569f1f0b9abce8d3416cf162e75))


### Bug Fixes

* **crawl:** report unreadable pages and honour per-request headers ([c58a8f6](https://github.com/us/crw/commit/c58a8f6e4d09bff7c5686b1db093f1571fa47988))
* **deps:** move PDF parsing to lopdf 0.42, clearing RUSTSEC-2026-0187 ([10f4341](https://github.com/us/crw/commit/10f4341eaa9bb957e5b2bcfb7424fdb131e844b1))
* **extract:** enforce structured output on the chat transports ([aeb55ca](https://github.com/us/crw/commit/aeb55ca844b32197859252679d9a28290aab31d7))
* **renderer:** don't feed binary bodies to the HTML extractor ([ab5e93e](https://github.com/us/crw/commit/ab5e93e6d116ed1aa5a17c5a4193122fb18b035e))
* **renderer:** keep the binary-body check off real pages ([4f741d5](https://github.com/us/crw/commit/4f741d57d03170617b30e6dbbc4e83e7af6afbff))
* **scrape:** classify a wall and an empty result as failures ([96a4b43](https://github.com/us/crw/commit/96a4b4395366cafcd1a6314b7a0af8fb6db82cab))

## [0.32.0](https://github.com/us/crw/compare/v0.31.0...v0.32.0) (2026-08-24)


### Features

* **map:** return discovered sitemap document URLs ([c65ea1c](https://github.com/us/crw/commit/c65ea1c607609b3f6c2e7874f2789c307fb56fa6)), closes [#440](https://github.com/us/crw/issues/440)
* **setup:** register MCP with detected agents on scripted setup ([2cb5f71](https://github.com/us/crw/commit/2cb5f711f48f8bbf04def1e6a62dc44ed3939272))


### Bug Fixes

* **browse:** satisfy the lints Rust 1.98 turned on ([a338091](https://github.com/us/crw/commit/a338091983cf697d84bf2e51d251c7538c45832b))
* **map:** report a sitemap by retrieval, not by entry count ([38b1c1f](https://github.com/us/crw/commit/38b1c1ffd1e4e881e25ea20ffebf17bfc90fa43f)), closes [#440](https://github.com/us/crw/issues/440)
* **mcp:** bound the map sitemaps list like the links list ([579910a](https://github.com/us/crw/commit/579910a5259a81cc80ad199fddeeed3e43fd54be)), closes [#440](https://github.com/us/crw/issues/440)
* **mcp:** pair the Smithery API key with the cloud API URL ([566eb85](https://github.com/us/crw/commit/566eb85eaa1d1fa6b3a2fda491f49816ea244a23))
* **renderer:** stop treating a cleared page as a Cloudflare challenge ([0b91afb](https://github.com/us/crw/commit/0b91afb6f19ed0458cd09a7edcc3e19d1c38b453))
* **research:** restore arXiv coverage and unbreak the OpenAlex pool ([a942b6d](https://github.com/us/crw/commit/a942b6d303dec0e2461062cab2c74dedf0ba0ec8))
* **sdk:** follow batch pagination and stop on cancel in both SDKs ([47dd99b](https://github.com/us/crw/commit/47dd99b9ee4b56b13c86d44173af7b1a3ed70893))

## [0.31.0](https://github.com/us/crw/compare/v0.30.0...v0.31.0) (2026-08-18)


### Features

* **search:** carry a paid-rescue entitlement to the search backend ([d7812a0](https://github.com/us/crw/commit/d7812a0e62fd4f5d92660df3254ce01146f78d8e))
* **search:** per-request query-expand override and deadline-bounded scout ([8436b43](https://github.com/us/crw/commit/8436b434ca3b5ebc615bc81337ca7ec27e2c5118))
* **search:** snippet-first lazy-scrape answer path (gated, default off) ([32382c4](https://github.com/us/crw/commit/32382c46f5bcb015b2d4a3c38a241a75ae33064b))
* **setup:** offer MCP registration for detected AI tools ([8d78c0c](https://github.com/us/crw/commit/8d78c0cf937c0988e4de189ec5ed5198bb7b95a5))
* simplify onboarding and align documentation truth ([9748877](https://github.com/us/crw/commit/974887780f0653ec8a96f450eb79843088533d8d))


### Bug Fixes

* **cli:** drop emoji from setup output ([a781671](https://github.com/us/crw/commit/a781671b3ad7ff4125b2689d1ac3422906319245))
* **cli:** keep the smoke fixture inside the published crate ([b3f85c6](https://github.com/us/crw/commit/b3f85c61d1539e79deba09cc8643fb6b44131d46))
* **config:** pin the deployed config shape, and sync the embedded spec ([16ea2ef](https://github.com/us/crw/commit/16ea2efe188e3dabe3e24ccb5b28e9fb50983b2f))
* **crawl:** apply the block verdict on crawl, batch and extract ([def3f9c](https://github.com/us/crw/commit/def3f9c7dd2a1334d1cb26b5cca605f59a3449ea))
* **deps:** hold pdf-inspector at 0.1.6, 0.1.7 loses page content ([aef4719](https://github.com/us/crw/commit/aef471913b82e526a758263639b461f11a2943f7))
* **extract:** retry an LLM POST that died before reaching the provider ([a9da7db](https://github.com/us/crw/commit/a9da7db01e78b76795b3f69073eec19577205447))
* **extract:** stop calling valid non-HTML content an anti-bot block ([04c5f63](https://github.com/us/crw/commit/04c5f6370dc864e10dfd56473fed833d545ef1d3))
* **install:** resolve latest via GitHub redirect, not the REST API ([cd78a60](https://github.com/us/crw/commit/cd78a6099bbc64da2faedbece82a453b81b0ff85))
* **renderer:** report a blackholed origin as unreachable, not a timeout ([6250190](https://github.com/us/crw/commit/625019081de6e086e520774bba7b4541aaca2d54))
* **renderer:** search for &lt;/body&gt; after &lt;body&gt;, not from the start ([28564bb](https://github.com/us/crw/commit/28564bbb129b526bc931b26149877ad0094d3f46))
* **scrape:** stop returning an origin error page as a successful scrape ([13106ae](https://github.com/us/crw/commit/13106aed62def301ad4ed853827a2bf598a70d86))
* **scrape:** stop selling registrar parking pages as content ([68f4545](https://github.com/us/crw/commit/68f45456231bfc6895db81131b59a92ce1f14b6d))

## [0.30.0](https://github.com/us/crw/compare/v0.29.0...v0.30.0) (2026-08-07)


### Features

* **mcp:** add option to hide credit-billing fields ([bc951f1](https://github.com/us/crw/commit/bc951f1ce687657341c8844e173b7664632c65a5))
* **renderer:** make the interactive render reserve configurable ([9fdcde8](https://github.com/us/crw/commit/9fdcde8d5ee071cc75e933b2dfdb92c7c4172508))


### Bug Fixes

* **extract:** drop single-render nav menus under onlyMainContent ([c5bd7e6](https://github.com/us/crw/commit/c5bd7e6f27ec56abbc82eb1394cc0fef03964d34))
* **mcp:** scope credit-field strip and honor config in proxy mode ([b8899d6](https://github.com/us/crw/commit/b8899d66b2021ae9d14e79bca3e5634c1756610d))
* **renderer:** attribute nav-budget log to the real renderer tier ([a8af83a](https://github.com/us/crw/commit/a8af83a4539a0e12fd797563c13b0d0344a1af41))
* **renderer:** classify a blackholed origin with a hung proxy rescue as unreachable ([329c478](https://github.com/us/crw/commit/329c478ccc2e942159204ab9516106430f3909ba))
* **renderer:** close the guard's remaining fail-open and budget holes ([1f5edeb](https://github.com/us/crw/commit/1f5edeba3e35427cb27abc8e23647b4c2bf0c477))
* **renderer:** keep the outbound guard closed under teardown and pressure ([4695bfa](https://github.com/us/crw/commit/4695bfaa6a1f3f739d2f6888c1a376db77c06c22))
* **renderer:** reap cancelled legacy renders and keep denials attributable ([27807f6](https://github.com/us/crw/commit/27807f672361639fea2a4707c7da8c91ba715bd7))
* **renderer:** stop releasing unjudged requests at render teardown ([d57f6a4](https://github.com/us/crw/commit/d57f6a411cff2c6c009a54b43b2daef79583e437))
* **renderer:** validate outbound destinations in the CDP render tiers ([30ca299](https://github.com/us/crw/commit/30ca299d15b65b352e67edf90ccf28eb33f6cc02))


### Performance

* **crawl:** stop rendering JSON bodies that score low on quality ([a973993](https://github.com/us/crw/commit/a973993dd91ede70c658f5fd92ff0183a9577012))
* **renderer:** cut chrome challenge retries 3 to 1 in docker config ([81774c7](https://github.com/us/crw/commit/81774c767e09ab1be05c2ff4aff3d29d0e638531))

## [0.29.0](https://github.com/us/crw/compare/v0.28.0...v0.29.0) (2026-08-04)


### Features

* **extract:** expand table rowspan/colspan into a flat grid ([0f486aa](https://github.com/us/crw/commit/0f486aa556fda6e24f2b683e9f593ae39f8013d4))
* **extract:** support openai-responses LLM provider ([ed551e3](https://github.com/us/crw/commit/ed551e3257da61a238efc188c9c064462591851d))
* **renderer:** cf_clearance cookie cache — solve a Cloudflare challenge once, reuse across the host ([c9b6e6d](https://github.com/us/crw/commit/c9b6e6d5cafb361cbfc637dc34c3e1acd1cef96b))
* **renderer:** decouple chrome_proxy arm pool from renderer.pool_size ([3b0ef22](https://github.com/us/crw/commit/3b0ef229802677fe29a74f1b06b4582be323f7c7))
* **renderer:** fire the cloak CF-recovery arm on a fresh budget (gated) ([9f1e5ea](https://github.com/us/crw/commit/9f1e5ea5555bbf29cd41e454902be0cd804a15e4))


### Bug Fixes

* **antibot:** catch Reddit/Cloudflare/Vercel block pages sent as 200 ([e7b2f5b](https://github.com/us/crw/commit/e7b2f5b988aec7188592ad4d128e3f8f1115d556))
* **antibot:** catch Vercel block pages that beat the markdown guard ([0d95dad](https://github.com/us/crw/commit/0d95dadc91c1583f8ef482767854bcea9932f792))
* **core:** stop SSRF guard over-blocking public /16s ([555d62b](https://github.com/us/crw/commit/555d62bc2e55fd0ccb870ab4b5f6732281393a1d))
* **extract:** drop two over-broad boilerplate patterns ([ee5993c](https://github.com/us/crw/commit/ee5993c9d03705f165f05a849346ad416662c25f))
* **extract:** keep Elementor page content and collapse repeated nav ([86c1d2d](https://github.com/us/crw/commit/86c1d2d1ab4c92e3b85c6a6530c92aa4f5ad2df8))
* **extract:** stop deleting article content under onlyMainContent ([682a731](https://github.com/us/crw/commit/682a731c56bf31da1b14f716ae26a227de8c6285))
* **extract:** validate Responses status and stop echoing error bodies ([9cd06f4](https://github.com/us/crw/commit/9cd06f43bd77fc48863c51e6906e8d3d1bd76657))
* **mcp:** stop advertising an output schema the proxy cannot honour ([e76bcbc](https://github.com/us/crw/commit/e76bcbcdbb37291cedadd122a59d104c0c7683f8)), closes [#391](https://github.com/us/crw/issues/391)
* **renderer:** cloak solves cold hosts on a fresh exit IP, not a pinned one ([c2403f2](https://github.com/us/crw/commit/c2403f25013598ea5be162a66605649b288fde5e))
* **renderer:** pool the chrome_proxy tier so its targets get reaped ([1bf32e8](https://github.com/us/crw/commit/1bf32e8caf058bde8016e17af11d0458472ee21e))
* **renderer:** reap orphaned chrome targets on cancelled renders ([727a041](https://github.com/us/crw/commit/727a0419a7f91bf0de1414d0324565b40917fd79))
* **renderer:** stop anti-bot blocks from stranding the recovery tier ([223de6c](https://github.com/us/crw/commit/223de6c4c32ff4ba1bd1f13fdf9ed310a3a6f540))
* **renderer:** stop discarding good content when the JS ladder fails ([6d36665](https://github.com/us/crw/commit/6d366651de0801525857e95e16569d242daf3e68))
* **scrape:** stop reporting a thin page as an anti-bot block ([544d4aa](https://github.com/us/crw/commit/544d4aa1a76bff2789c1d368d15c665e630bdbd9))
* **scrape:** stop selling a CDN's error page as the page that was asked for ([d9ddca9](https://github.com/us/crw/commit/d9ddca9e9a22eb1d108e1f34bbd182543f67c54f))
* **search:** validate `lang` at the API boundary ([52711fe](https://github.com/us/crw/commit/52711fe42b1acbdff54b18b57f1e44653c2aad7c))

## [0.28.0](https://github.com/us/crw/compare/v0.27.1...v0.28.0) (2026-07-23)


### Features

* **sdk:** add typed response object interfaces ([a2acacb](https://github.com/us/crw/commit/a2acacb1e6cbf3077fdd089f710cac75eb7eabda)), closes [#361](https://github.com/us/crw/issues/361)


### Bug Fixes

* **core:** bound SSRF DNS resolution with an 8s timeout ([4b542dc](https://github.com/us/crw/commit/4b542dc65dd01465cc0e917f4607dc9095d00e18))
* **crawl:** accept the nested scrapeOptions shape the spec publishes ([c568333](https://github.com/us/crw/commit/c5683334414df28525c7efb42332fb2e2165858f))
* **openapi:** re-sync the docs copy of the 3.0 spec ([ffe8618](https://github.com/us/crw/commit/ffe8618b24cece724ecc62d2f8d044d37d3816a4))
* **openapi:** sync the spec with the real types, and guard it in CI ([dcc0fcc](https://github.com/us/crw/commit/dcc0fcc77d8b926fe4744564072d59b81f4dcef6))
* **renderer:** forward custom request headers on the CDP path ([a0677f7](https://github.com/us/crw/commit/a0677f7a75d58b5330def3ec88527f60d50a9351)), closes [#351](https://github.com/us/crw/issues/351)
* **renderer:** stop misclassifying &gt;500KB pages as thin ([21c15dd](https://github.com/us/crw/commit/21c15dd7910afcd3b228d6f3c11e3dda9005b7b0))
* **renderer:** treat a blank caller UA as absent, document header scope ([69a2f8e](https://github.com/us/crw/commit/69a2f8e0f44f249a80f4fde3cec11232b6cae976))
* **search:** bound the per-result scrape budget for scrapeOptions ([97aa154](https://github.com/us/crw/commit/97aa15431c06b80bf2dbfaec37c381ec09b4e281))
* **v2:** honor location.languages as an Accept-Language header ([bac52cd](https://github.com/us/crw/commit/bac52cdf2a2fd505cc60322ef8140a2ec40d6d16))
* **v2:** honor renderJs on the Firecrawl-compat surface ([8491d5f](https://github.com/us/crw/commit/8491d5f4d2903b2d01999d457db4b32732aacc37)), closes [#346](https://github.com/us/crw/issues/346)
* **v2:** thread the extraction prompt through extract and the json format ([0f2650e](https://github.com/us/crw/commit/0f2650e45f96b715986b7fbc861ba817bcad2c54)), closes [#352](https://github.com/us/crw/issues/352)


### Performance

* **search:** parallelize enrichment DNS validation and dedup scout scrapes ([6e1ca78](https://github.com/us/crw/commit/6e1ca78ef3e8b79994e98e88b9d7f287d7ed204e))

## [0.27.1](https://github.com/us/crw/compare/v0.27.0...v0.27.1) (2026-07-22)


### Bug Fixes

* **packaging:** verify downloaded binaries against published checksums ([a181e69](https://github.com/us/crw/commit/a181e6906ce3427258ab34703c64c47be0957883))
* **search:** distinguish a degraded backend from a zero-result query ([c8c031a](https://github.com/us/crw/commit/c8c031a13793d96bbd05d4ebabd1846c5f88117a))

## [0.27.0](https://github.com/us/crw/compare/v0.26.1...v0.27.0) (2026-07-21)


### Features

* **docker:** make published bind address configurable ([79ac8f7](https://github.com/us/crw/commit/79ac8f700895694a05d7c2f097617930e0784892))
* **renderer:** route learned CF-managed domains straight to cloak ([884ed63](https://github.com/us/crw/commit/884ed635b19af2dd3b80092deb83072ff2f1982a))


### Bug Fixes

* **compose:** make crw host port overridable via CRW_HOST_PORT ([3f0a1eb](https://github.com/us/crw/commit/3f0a1ebbdc7d0e749c29460c99a6953b171932d3))
* **crawl:** stop flagging cleared managed pages as CF challenges ([9d81efe](https://github.com/us/crw/commit/9d81efebd33d7ad34f0c1b64f73f6bc64bbc8f7b))

## [0.26.1](https://github.com/us/crw/compare/v0.26.0...v0.26.1) (2026-07-21)


### Bug Fixes

* **extract:** count MAX_USER_PROMPT_CHARS as Unicode scalars ([ea798f5](https://github.com/us/crw/commit/ea798f5abf9df7b4448cb1d5732b8ac5511d37b6))
* **extract:** count maxChars as Unicode scalars ([f319de6](https://github.com/us/crw/commit/f319de682a274e2b2c62f514fe19834deb581cad))
* **server:** require auth on admin and metrics routes, restrict CORS ([1a66247](https://github.com/us/crw/commit/1a662473da9a98173c4f7e6d42280049799d3895))

## [0.26.0](https://github.com/us/crw/compare/v0.25.2...v0.26.0) (2026-07-19)


### Features

* **extract:** expose extracted images in scrape response ([7d632ef](https://github.com/us/crw/commit/7d632ef56cd20fd9a30784bb400b19593cdad74e))
* **renderer:** let the cloak arm self-provision its residential proxy ([35bc472](https://github.com/us/crw/commit/35bc4728913628f310f0872573c3bb7b5b93b87f))
* **renderer:** send x-deadline-ms to the cloak sidecar mirror call ([0de10e2](https://github.com/us/crw/commit/0de10e276a4e04ffa595ff0adc06e146bedc725c))
* **search:** passage-select + snippet-first for the answer path ([88f2e93](https://github.com/us/crw/commit/88f2e93bc43469990f3fc197f2652f7e74565f49))
* **server:** add Kimi Code compat routes (/kimi/search, /kimi/fetch) ([5a241e5](https://github.com/us/crw/commit/5a241e5f2fd810d18d7fa077f3b3e036a92ec5fd))


### Bug Fixes

* **renderer:** give chrome_proxy recovery arm its own budget and load-shed it ([1a3942b](https://github.com/us/crw/commit/1a3942b02efe659377e8dcde6986b9b2ea09db6f))
* **server:** add success field to /v1/extract responses ([4f386ed](https://github.com/us/crw/commit/4f386ed2acd404b2b7b5b540bcb2079dab4451be)), closes [#318](https://github.com/us/crw/issues/318)

## [0.25.2](https://github.com/us/crw/compare/v0.25.1...v0.25.2) (2026-07-17)


### Bug Fixes

* **release:** stop the mcp-registry verify failing on a published version ([24cebb0](https://github.com/us/crw/commit/24cebb001cd23e1b7b0a31024795a75d82349de0))
* **renderer:** fire chrome_proxy recovery arm under the default deadline ([e6c19a1](https://github.com/us/crw/commit/e6c19a1fc71b1ee422f8c6391737f3503f8b684f))
* **renderer:** suppress chrome_proxy on antibot-detected fingerprint walls ([ff09f30](https://github.com/us/crw/commit/ff09f3004c76290ed9cd9b376ed774ed20ae626b))
* surface and recover HTTP-200 Wikimedia datacenter block shell ([a148f60](https://github.com/us/crw/commit/a148f609fd15e430481352a794eaacde6851bd8c))

## [0.25.1](https://github.com/us/crw/compare/v0.25.0...v0.25.1) (2026-07-16)


### Bug Fixes

* **browse:** stop a rejected multibyte url from panicking the log path ([66a394d](https://github.com/us/crw/commit/66a394d139e8d6d14371953fef4cc04e2d919b61))
* **extract:** stop a multibyte value from panicking the basis scan ([5efddc4](https://github.com/us/crw/commit/5efddc42f3f8ed48a311c4f6047a4c32122dab3c))
* **renderer:** avoid panic slicing multibyte HTML at the scan-size cap ([95fe189](https://github.com/us/crw/commit/95fe1894e6d98b6e32ef58fd9110020162e2655b))

## [0.25.0](https://github.com/us/crw/compare/v0.24.1...v0.25.0) (2026-07-16)


### Features

* **engine:** add opt-in cloak Turnstile-solver recovery tier ([41f780e](https://github.com/us/crw/commit/41f780e0ea5d4e74d363a79cd108b33663b00bb1))
* **extract:** add canonical cancellation lifecycle ([635679f](https://github.com/us/crw/commit/635679f3c279d1961db1ad021c3eb2bd800a34c4))


### Bug Fixes

* **engine:** detect large Cloudflare challenge pages and return clean blocks ([b3e8158](https://github.com/us/crw/commit/b3e81585594c030a922df72af1a811d4fb8cc0d5))
* **extract:** carry selector_no_match through the full pipeline for include_tags ([819372d](https://github.com/us/crw/commit/819372deb66071efbf37d6b08e5b119f6f78f7a7))
* **extract:** don't relabel a finished job as cancelled ([cb05be2](https://github.com/us/crw/commit/cb05be2d590f7310887cb40485299c2d037cd911))
* **extract:** enforce lifecycle expiry invariants ([903fbb9](https://github.com/us/crw/commit/903fbb9475d6c7680690653db825df0903e5c830))
* **extract:** return empty + selector_no_match when a selector matches nothing ([7a1ac76](https://github.com/us/crw/commit/7a1ac760d30213fbcbf74cb2d8694ffc4c9fc34f))
* **map:** bound the seed SSRF check and widen the latched direct-rescue ([b55e081](https://github.com/us/crw/commit/b55e0817c9c9cd6628d404a0fbd7572759393834))
* **map:** stop returning 504 with zero URLs on sites without a sitemap ([159b0a3](https://github.com/us/crw/commit/159b0a34f5a273fe7ef38dd5e78cc11307b5cb46))
* **mcp:** keep the success envelope on extract lifecycle tools ([0bff321](https://github.com/us/crw/commit/0bff32141e1711a969b6bba6f51da12fbba43636))

## [0.24.1](https://github.com/us/crw/compare/v0.24.0...v0.24.1) (2026-07-14)


### Bug Fixes

* **engine:** drop hickory-dns so direct egress resolves in Docker ([4cf098f](https://github.com/us/crw/commit/4cf098f471307e199c09575450c42c9f88ece87e))
* **renderer:** detect Chrome on Windows in embedded mode ([7d3bf0f](https://github.com/us/crw/commit/7d3bf0f032be394e0fc3fc63706b7f1e567c3296))

## [0.24.0](https://github.com/us/crw/compare/v0.23.0...v0.24.0) (2026-07-12)


### ⚠ BREAKING CHANGES

* **server:** the `monitor` cargo feature and the crw-monitor crate are removed. Self-hosted scheduled monitoring must be driven by an external scheduler calling the stateless change-tracking primitives.

### Features

* **bench:** live answer track + managed-endpoint support ([278d6d5](https://github.com/us/crw/commit/278d6d52fb694e6820f27014413fb9f9dfd9f742))
* **bench:** multi-track benchmark discipline ([887623c](https://github.com/us/crw/commit/887623c885c9a7299d34a622254f78a5882a3cb6))
* **extract:** per-field evidence contract (basis) ([273f2da](https://github.com/us/crw/commit/273f2da9c5ddf620264c2976b565fd7b7007097c))
* **mcp:** advertise server instructions and web-first tool guidance ([23cc08d](https://github.com/us/crw/commit/23cc08dfeb88dd9f732bf8e0580ba2138dc52e47))
* **server:** derive /v1/capabilities from the real build and config ([cd5818c](https://github.com/us/crw/commit/cd5818c63c19e4de9bada7b5ebdade4eda871fb2))
* **server:** native /v1/batch/scrape endpoint ([3a51f33](https://github.com/us/crw/commit/3a51f3364b47e744cbb040c4e4b823e3870cd5ae))


### Bug Fixes

* **engine:** accumulate LLM usage across every leg, not just the first ([c83de80](https://github.com/us/crw/commit/c83de80c0c368cfa7b9437c9b6e25faf840fd3a1))
* **mcp:** align instructions with advertised tools, scrub backend name ([392e390](https://github.com/us/crw/commit/392e3904e3aaea5c561e958eb15e96ad1980a480))
* **renderer:** keep chrome_proxy in the screenshot ladder for captures ([4152404](https://github.com/us/crw/commit/41524042081fe33d92fb96e45ee9f2c6a2626c29))
* **renderer:** recover blocked-egress scrapes and stop degenerate JS attempts ([376f8d9](https://github.com/us/crw/commit/376f8d98abfadee947c2df3b1320e418276e3978))
* **renderer:** recover connect-timeout blackholes via the fallback proxy ([1e14879](https://github.com/us/crw/commit/1e14879eb2325ad9d96d1231eaa656f3a3b68bc3))
* **sdk:** extract works against the managed API, and search stops discarding the answer ([612df13](https://github.com/us/crw/commit/612df13d3b8dfb1c37fe59046122733d04caef59))
* **server:** stop advertising extract and baseUrl the instance cannot honour ([db358b0](https://github.com/us/crw/commit/db358b09ba878abfb2e8c08fabb6a8ca2da5be37))
* stop leaking the search backend's name to users, and guard it ([22098d6](https://github.com/us/crw/commit/22098d6d464f8416dd09b576fd58d87a7cf4e4fd))


### Code Refactoring

* **server:** remove the stateful monitor layer from open core ([bf6d221](https://github.com/us/crw/commit/bf6d221ed32111bda21e4ae184a42ff6da9b2143))

## [0.23.0](https://github.com/us/crw/compare/v0.22.0...v0.23.0) (2026-07-09)


### ⚠ BREAKING CHANGES

* **server:** SDK extract() now returns a per-URL results array instead of a merged object, and no longer accepts systemPrompt or baseUrl.

### Features

* **server:** native /v1/extract endpoint ([b5fc494](https://github.com/us/crw/commit/b5fc49441a440da37f9a094fb68a9a813380a814))
* **server:** reserve interactive capacity from batch + plan-scaled width ([ada487d](https://github.com/us/crw/commit/ada487de8b8b7b98ece7eed012da0d406e2d21de))


### Bug Fixes

* **docker:** CARGO_BUILD_JOBS via env, not empty -j flag ([37282d2](https://github.com/us/crw/commit/37282d2bbd2fd38d50c8f0cfc1977bcb5fa19ff9))


### Performance

* **docker:** build only requested binaries via CARGO_PKGS arg ([98b6626](https://github.com/us/crw/commit/98b6626bc949cc1b89401306b5bb31ab47e60b89))

## [0.22.0](https://github.com/us/crw/compare/v0.21.3...v0.22.0) (2026-07-09)


### Features

* **cli:** non-interactive cloud setup via 'crw setup --api-key' ([e7cc4f9](https://github.com/us/crw/commit/e7cc4f99b29d88608b1fbe3359fab8ba179695ce))
* **installer:** connect to cloud when CRW_API_KEY is set ([fedb5de](https://github.com/us/crw/commit/fedb5de046da3578d2207ba40bf66671d198f9c9))
* **server:** batch scrape scale guards for 10k-URL submits ([9a3e0b6](https://github.com/us/crw/commit/9a3e0b64b0a0b6663315912c205f4278b8419801))


### Bug Fixes

* **clippy:** satisfy clippy 1.97 lints (for_kv_map, manual_filter) ([ed4522d](https://github.com/us/crw/commit/ed4522d943770999717531fe07cf75b17611697d))
* **mcp:** launch server via 'npx -y crw-mcp' so fresh installs work ([a574a61](https://github.com/us/crw/commit/a574a61d587cc6e287a7d9d38f63ce42ada3e558))
* **server:** cancelled crawl/batch jobs reach a terminal state ([fee388c](https://github.com/us/crw/commit/fee388cf3cc5570c5980ae60d73fe5a85f658d36))


### Performance

* **docker:** cargo-chef dependency layer for faster engine builds ([603acfa](https://github.com/us/crw/commit/603acfa94850ca3face85295d6091e11a7b6ade2))
* **server:** raise batch URL validation concurrency to 256 ([651d3c0](https://github.com/us/crw/commit/651d3c0a6a3d6451492aa725e7a387669f3d7103))

## [0.21.3](https://github.com/us/crw/compare/v0.21.2...v0.21.3) (2026-07-08)


### Bug Fixes

* **ci:** let release doc-sync pushes bypass branch protection ([7510d1e](https://github.com/us/crw/commit/7510d1ec6d28e431ab734a040aa423a756c842f8))

## [0.21.2](https://github.com/us/crw/compare/v0.21.1...v0.21.2) (2026-07-08)


### Bug Fixes

* **renderer:** load images/media/fonts for screenshots ([2310e5c](https://github.com/us/crw/commit/2310e5cf0b18447c77dd37807b7a28dc78cb9dfc))
* **renderer:** resolve CDP ws host to IP for Chromium 148+ rebinding guard ([b197b95](https://github.com/us/crw/commit/b197b950140b772b313137868fd8dc627e834c37))

## [0.21.1](https://github.com/us/crw/compare/v0.21.0...v0.21.1) (2026-07-07)


### Bug Fixes

* **scrape:** detect modern Cloudflare Turnstile 200 interstitial ([ce3771f](https://github.com/us/crw/commit/ce3771fbbe5f7fd3da1ea90761594ba3a2032633)), closes [#350](https://github.com/us/crw/issues/350)
* **scrape:** scan full html for CF challenge markers, not an 80KB prefix ([99fe2b2](https://github.com/us/crw/commit/99fe2b2d6dd3d998d9e3a3d8c30f91b032b43671)), closes [#350](https://github.com/us/crw/issues/350)

## [0.21.0](https://github.com/us/crw/compare/v0.20.0...v0.21.0) (2026-07-06)


### ⚠ BREAKING CHANGES

* **api:** error responses now use `errorCode` instead of `error_code`. The managed API already strips the field, so managed clients are unaffected; self-hosted clients parsing `error_code` should read `errorCode`.

### Features

* **cli:** add crw bench FRAMES harness ([fb78bcb](https://github.com/us/crw/commit/fb78bcb57b3add83db28e5ecdbaf39ef39d067fe))
* **cli:** bench A/B flags, concurrency, crash-safe writes ([7eb059e](https://github.com/us/crw/commit/7eb059edac5ea1f857aca34e97a83145928064ee))
* **core:** add evidence & provenance primitives ([4a638a0](https://github.com/us/crw/commit/4a638a08e5e1ee3502854e20ae01afd885aa2353))
* **core:** expose sourceHash on scrape responses ([b0d89f9](https://github.com/us/crw/commit/b0d89f925d98a36bb7ad3cff9b28a7ec1f5a238f))
* **extract:** prompt-based extraction and full meta-tag metadata ([6453204](https://github.com/us/crw/commit/645320407c254768f91e75f391350035a11342ba))
* **proxy:** retry with default country on residential CONNECT tunnel failure ([8aafdc8](https://github.com/us/crw/commit/8aafdc8a598d3e3aca0ef714749382a926f8a32a))
* **search:** thread per-request country to result-page scraping ([be3b0d1](https://github.com/us/crw/commit/be3b0d1797d7559adc4e459b89aa23bf1c4f3832))
* **server:** add /firecrawl/* compat namespace, own /v1 as native API ([d9cb3b8](https://github.com/us/crw/commit/d9cb3b87a8ad36c75788793b236a822596370875))


### Bug Fixes

* **api:** rename error_code response field to errorCode ([e4df682](https://github.com/us/crw/commit/e4df682b863821ab4c71752881ca7304e5a718ad))
* **cli:** repair clap arg conflict that panicked debug builds ([f2a6b77](https://github.com/us/crw/commit/f2a6b7798fcdb6bd1c1badc420ad8bd517b6ae67))
* **docs:** add redirect stubs for pre-flatten legacy doc URLs ([a1f29dc](https://github.com/us/crw/commit/a1f29dc9b3f4573bef96a7a4724846477aa7ab6c))
* **extract:** unify untrusted-content fencing; nonce-fence the change judge ([192b9d7](https://github.com/us/crw/commit/192b9d742cb4455f70370c737afd29761189018a))
* **renderer:** cap full-page screenshot height to avoid OOM ([c5f555d](https://github.com/us/crw/commit/c5f555de54b41a088e2be66fa7c2be6333c7ac5d)), closes [#161](https://github.com/us/crw/issues/161)
* **renderer:** don't browser-render thin pages that ship no JS ([f42f14a](https://github.com/us/crw/commit/f42f14acfdde646ec2223832b138f3cf2952531c))
* **scrape:** report anti-bot/challenge pages as blocked, not success ([d06f051](https://github.com/us/crw/commit/d06f05189f8bec911c63dada4c27d1b5daf8e478))
* **search:** charset-aware scrape decode + per-result error + neutral answer warnings ([a9870e2](https://github.com/us/crw/commit/a9870e2faa25a23de0d004054c37a7f04f026fa8))

## [0.20.0](https://github.com/us/crw/compare/v0.19.0...v0.20.0) (2026-07-01)


### Features

* **map:** escalate anti-bot-gated sitemaps through the JS renderer ([2634a7e](https://github.com/us/crw/commit/2634a7e0a5c2670d8075ef1ef5547716e62ad2e3))
* **map:** fix URL discovery on hard sites + configurable discovery limit ([f5fe1f4](https://github.com/us/crw/commit/f5fe1f4a9487643e7e58ef7d5c29e5d988fcdc42))


### Bug Fixes

* **renderer:** flat 1-credit cost for every renderer ([35a604c](https://github.com/us/crw/commit/35a604cabf375d5e956adc0ec18f017e57309e79))

## [0.19.0](https://github.com/us/crw/compare/v0.18.3...v0.19.0) (2026-06-28)


### Features

* **renderer:** proxy-retry on origin rate-limit (429) ([da7ecda](https://github.com/us/crw/commit/da7ecdaff97b6d9aa995f4353afeadae91b328ef))
* **renderer:** relaxed-TLS fallback for cert-broken origins ([13d39f6](https://github.com/us/crw/commit/13d39f692d42cc64f00389bf55943dd51a6a49ad))


### Performance

* **engine:** offload HTML extraction off the async reactor ([1683153](https://github.com/us/crw/commit/16831532dff80047fd9f9039aafc43b284e8dbca))

## [0.18.3](https://github.com/us/crw/compare/v0.18.2...v0.18.3) (2026-06-23)


### Bug Fixes

* **renderer:** strip "Mozilla" UA prefix for lightpanda (it rejects it) ([fda6139](https://github.com/us/crw/commit/fda6139a74c3c57aa38665d93e5123090bc71a32))

## [0.18.2](https://github.com/us/crw/compare/v0.18.1...v0.18.2) (2026-06-23)


### Bug Fixes

* **renderer:** send a modern UA on the CDP path (setUserAgentOverride) ([ffcf564](https://github.com/us/crw/commit/ffcf5640384d49bf5ebe2c72e8ba91001bf2e931))

## [0.18.1](https://github.com/us/crw/compare/v0.18.0...v0.18.1) (2026-06-23)


### Bug Fixes

* **npm:** ship bin/install.js + bin/agents.js in the crw-mcp package ([437dbc7](https://github.com/us/crw/commit/437dbc760630e58819cfcb860d84dfb3ba5061b5))

## [0.18.0](https://github.com/us/crw/compare/v0.17.0...v0.18.0) (2026-06-23)


### Features

* **extract:** optional reasoning_effort config field ([e677190](https://github.com/us/crw/commit/e677190a6c54d0987e09ac9dcc5580f5df28371a))
* **install:** auto-launch `crw setup` after install + conversion-tuned copy ([5cc35f9](https://github.com/us/crw/commit/5cc35f915c54827481fbfc136d712928a84e66b0))
* **mcp:** add `install` command that wires skill + MCP for all agents ([4b41621](https://github.com/us/crw/commit/4b416214fb09930a22338521b089fa82683836df))


### Bug Fixes

* **ci:** rebase-retry docs-sync push + sync 0.17.0 changelog ([597aa90](https://github.com/us/crw/commit/597aa90b56ad5188691e844e29f5a849a54c092e))
* **install:** default to the crw CLI + drop the musl/glibc gate ([9958273](https://github.com/us/crw/commit/9958273bae8a5d954991b6a863dfee6ed7ef669a))
* **install:** drop the GB figure from local, surface 500 credits everywhere ([f997aa0](https://github.com/us/crw/commit/f997aa0e75007db2a4ee9fe4a4cc191bf00da0d0))
* **mcp:** clarify crawl/parse jsonSchema arg for MCP clients ([91be697](https://github.com/us/crw/commit/91be6977f88c259bdc2c846be92a183308d62ebe))
* **mcp:** static musl linux binaries + correct `claude mcp add` docs ([75333d6](https://github.com/us/crw/commit/75333d678e4112a1d03ca8d1c416fd989345cce0))
* **server:** make crw- model-prefix boot guard opt-in ([5cb867c](https://github.com/us/crw/commit/5cb867c17aeac45e03d30cd11897a7fc9a5b9e5f))
* **stealth:** bump UA + Sec-Ch-Ua from Chrome 131 to 150 ([695863c](https://github.com/us/crw/commit/695863cb09279e3bdee06928cbfb8b120a74e61b))

## [0.17.0](https://github.com/us/crw/compare/v0.16.0...v0.17.0) (2026-06-21)


### Features

* **renderer:** add opt-in Camoufox stealth renderer tier ([744beda](https://github.com/us/crw/commit/744beda540fad3e17b6d9c1d2127cad30ab83767))
* **renderer:** conditional hedge + event-driven readiness for p90 ([9065007](https://github.com/us/crw/commit/90650079d8f34e65cf67f22aad5bf96f62c580ef))
* **scrape:** add screenshot output format via CDP capture ([61e03e7](https://github.com/us/crw/commit/61e03e71b8dda137dffa730bcb864660009b270d)), closes [#161](https://github.com/us/crw/issues/161)
* **sdk:** add Research API methods to TS + Python SDKs ([3a2f710](https://github.com/us/crw/commit/3a2f71062b00acd0c67092fc5da7bb4caa1cf527))
* **search:** add Firecrawl-compatible research API engine layer ([ba1a87c](https://github.com/us/crw/commit/ba1a87c568da7f152f33cef63b188180ec210a29))
* **search:** overlap query-expansion scrape with original (C1) ([4f6147e](https://github.com/us/crw/commit/4f6147e8ef7ab3146387bad4cf0902e587d1660c))
* **skills:** add crw agent skill set ([0ddbe01](https://github.com/us/crw/commit/0ddbe010fdfe484f2c58db773569d85989441372))
* **skills:** publish crw-research agent skill + docs install command ([4638715](https://github.com/us/crw/commit/4638715bed7d34db0c3a08ec49be6b4a80f39791))


### Bug Fixes

* **docs:** render :::tabs and :::callouts in prerendered pages ([f3a495a](https://github.com/us/crw/commit/f3a495ac745598eddc83926466dede60fd7d4fa0))
* **map:** render SPA shells during URL discovery ([0ec4bf9](https://github.com/us/crw/commit/0ec4bf9b7c405e98def0b6f7ab3f73bf6320c275)), closes [#166](https://github.com/us/crw/issues/166)
* **mcp,sdk:** drop phantom search country param, export CrwApiError ([58b8e5c](https://github.com/us/crw/commit/58b8e5cd67347c3f4f7c8ebd341236873ba201b9))
* **pdf:** bound sandbox child address space to prevent false pdf_too_large ([06acb83](https://github.com/us/crw/commit/06acb8331490713967cf95bd40005c5af839373b))
* **proxy:** normalize empty CRW_CRAWLER__PROXY to None ([#154](https://github.com/us/crw/issues/154)) ([b3d0fe9](https://github.com/us/crw/commit/b3d0fe996a2d0e2b8f3231c55f6ed86f0b14552b))
* **scrape:** capture screenshot outside the nav-budget race ([4021b50](https://github.com/us/crw/commit/4021b5084db3b24b1f4c143f7729aa268006a039))
* **search:** resolve arXiv inspect via Semantic Scholar ([70126c6](https://github.com/us/crw/commit/70126c6e5e3c07fb7ad05400424adbdfdf129563))


### Performance

* **search:** research concurrency 4-&gt;8, cache cap 20k-&gt;3k ([e3a6ac3](https://github.com/us/crw/commit/e3a6ac3bef2a901a9f87b1cb710d594154ebe00f))

## [0.16.0](https://github.com/us/crw/compare/v0.15.2...v0.16.0) (2026-06-14)


### Features

* **mcp:** optimize MCP server for context, weight, and conformance ([aac7999](https://github.com/us/crw/commit/aac7999b9379fd8b6ef818ce37f78634416f79c1))
* **proxy:** add proxy list + rotation primitives and HTTP-path rotation ([776e9fb](https://github.com/us/crw/commit/776e9fbad4ee509ec5201020772169d151e0587f))
* **proxy:** rotate the JS/Chrome (CDP) path per request ([422ac09](https://github.com/us/crw/commit/422ac09c1f4dc2549a54e1079cec18330ccf0ea0))
* **proxy:** v2 BYOP plumbing + honest docs + verification harness ([0983ba3](https://github.com/us/crw/commit/0983ba38ad1537b21ecfdc658bdda7a79c0b5437))


### Bug Fixes

* **extract:** stop doubling /v1 in structured-extraction chat URL ([d8b8ebc](https://github.com/us/crw/commit/d8b8ebc887eca97ca75ae1eb1893429bc547e80e))
* **extract:** unify Anthropic structured URL, stop /v1/messages doubling ([90ce3dd](https://github.com/us/crw/commit/90ce3dd5479060eee0a3319e78d3d7653984e53c))
* **proxy:** accept snake_case proxy_list alias on v1 ScrapeRequest/CrawlRequest ([a8e7b71](https://github.com/us/crw/commit/a8e7b71d891355912dbfc1ad23a1d0e6f6bfd865))
* **proxy:** CLI crawl/map --proxy reaches the JS/CDP tier (round-4 review) ([6ee7175](https://github.com/us/crw/commit/6ee71755ce656b6ff32e4c1f4847e35655854035))
* **proxy:** resolve review findings (IP-leak/correctness hardening) ([72e0486](https://github.com/us/crw/commit/72e048683eceba19b676a4bca2c8186ad762d3e1))
* **proxy:** route /map discovery through the rotator (round-2 review) ([5ee06cf](https://github.com/us/crw/commit/5ee06cfb7e0c7e910a0ce0590597a277c6f49332))
* **proxy:** route crawl robots/sitemap egress through the rotator ([4835e7d](https://github.com/us/crw/commit/4835e7dc02263350ae7bbcf591a353258e308032))

## [0.15.2](https://github.com/us/crw/compare/v0.15.1...v0.15.2) (2026-06-12)


### Bug Fixes

* **mcp:** npm launcher downloads binary when platform pkg missing ([4ae1aa6](https://github.com/us/crw/commit/4ae1aa684f93c4c6a36fe157ce013700c5a9e6ea))

## [0.15.1](https://github.com/us/crw/compare/v0.15.0...v0.15.1) (2026-06-11)


### Bug Fixes

* **ci:** poll npm in verify_npm_sdk + expose ./package.json export ([ed185dd](https://github.com/us/crw/commit/ed185dd3fd34313e5babf1c9b71e08faab3918c5))

## [0.15.0](https://github.com/us/crw/compare/v0.14.0...v0.15.0) (2026-06-10)


### ⚠ BREAKING CHANGES

* CrwClient() with no API key now targets the cloud and raises if unauthenticated, instead of running locally. Set CRW_LOCAL=1 for the previous zero-config local behavior.

### Features

* add TypeScript SDK (crw-sdk) ([1dd96f7](https://github.com/us/crw/commit/1dd96f7037933f933773ef92d97b68af9134906a))
* cloud-first default + full client SDK parity ([21e819e](https://github.com/us/crw/commit/21e819ed8a863929bb67323c8b8c4b37ac5f712f))
* fold langchain/crewai adapters into crw.integrations extras ([cd49120](https://github.com/us/crw/commit/cd49120f957d23e06899d4628388e1aa8cd11842))
* **release:** publish crw-cli (and crw-browse) to crates.io ([b3d8004](https://github.com/us/crw/commit/b3d80046be72f1495985f6f21485c6fbdae4da7c))
* **search:** accept native SearXNG categories as passthrough ([b3bcc5d](https://github.com/us/crw/commit/b3bcc5d439fb37f214b76b96e053053765714e39))


### Bug Fixes

* **antibot:** detect Google rate-limit/bot-wall pages served with HTTP 200 ([08bb46e](https://github.com/us/crw/commit/08bb46e5e41d9933e1c9603239938dbd500323fe))
* **ci:** compile TS tests to JS so the SDK suite runs on Node 18/20 ([e1b7546](https://github.com/us/crw/commit/e1b75469af88cad612f93c64333508850864a981))
* **extract:** avoid doubling chat/completions in structured base_url ([3816bb6](https://github.com/us/crw/commit/3816bb6713dc0932d0b06179f2e37927dba95dfb))
* **map:** fold hyphen/underscore param spellings, add compare actions ([f34ae12](https://github.com/us/crw/commit/f34ae12844082db68d052b132c524eb5a4a4c9c1)), closes [#128](https://github.com/us/crw/issues/128)
* **npm:** declare node&gt;=18 engines on crw-mcp packages ([3c953fe](https://github.com/us/crw/commit/3c953feaa3c01d18f0dc05f36be339cb68d31470))
* **renderer:** reap CDP target + context on PoolGuard cancellation drop ([0eebadc](https://github.com/us/crw/commit/0eebadcb1a4360a0dad5b682301c181a0c328259))

## [0.14.0](https://github.com/us/crw/compare/v0.13.4...v0.14.0) (2026-06-08)


### Features

* **onboarding:** cloud-default messaging + api.fastcrw.com base URL ([4ccc92c](https://github.com/us/crw/commit/4ccc92c065027d900f0bd67e0273216bd76aa065))
* **pdf:** PDF→markdown via pdf-inspector with Firecrawl-compatible parsers + /v2/parse ([196b153](https://github.com/us/crw/commit/196b153db011807a80a2b19155ef0605a3ca692b))
* **search:** query-relevance rerank, list answers, multi-round latency guard ([ebafe83](https://github.com/us/crw/commit/ebafe8358283260df75a0d9629c59c8a1fcdad4a))


### Bug Fixes

* accept string env vars for auth.api_keys ([534f932](https://github.com/us/crw/commit/534f9320653c37aaba79e0db43ef9400b74b749b))
* **pdf:** vendor test fixture into each crate (preflight: no cross-crate include) ([2c7bfe9](https://github.com/us/crw/commit/2c7bfe93bbd38a384e84dab6daa5ae0fd2e55c65))
* **release:** scope out-of-crate include check to src/ only ([cd61fbf](https://github.com/us/crw/commit/cd61fbfd24046f6ef0a72e70e764189c39463fb6))
* **release:** verify apt/homebrew by artifact, not flaky status-ack ([7a572fd](https://github.com/us/crw/commit/7a572fd6e5b39117d316377919387e9e7ec8ad3b))

## [0.13.4](https://github.com/us/crw/compare/v0.13.3...v0.13.4) (2026-06-07)


### Bug Fixes

* **docker:** install aarch64 libc headers for cross-compile + CI guard ([8cd31ac](https://github.com/us/crw/commit/8cd31ac016177d3d2621e8ecfa03a027b1621a3a))

## [0.13.3](https://github.com/us/crw/compare/v0.13.2...v0.13.3) (2026-06-06)


### Bug Fixes

* **release:** stop verify-publish reporting false failures ([d57c8c6](https://github.com/us/crw/commit/d57c8c6285a014031bcf310386e83493c7dcd2f2))


### Performance

* **docker:** cross-compile arm64 instead of QEMU (2h -&gt; ~3min) ([a7cab42](https://github.com/us/crw/commit/a7cab423d11fd8a7474c587796f86eacf2c32df9))

## [0.13.2](https://github.com/us/crw/compare/v0.13.1...v0.13.2) (2026-06-06)


### Bug Fixes

* **server:** embed openapi spec inside the crate so it can publish ([e606cb9](https://github.com/us/crw/commit/e606cb9303cec3716b7dbffd4d848164486368ea))

## [0.13.1](https://github.com/us/crw/compare/v0.13.0...v0.13.1) (2026-06-06)


### Bug Fixes

* **release:** correct publish tier ordering + guard topology ([c84deed](https://github.com/us/crw/commit/c84deedeeeb2698f50d94247b770560cd6f3d0df))

## [0.13.0](https://github.com/us/crw/compare/v0.12.1...v0.13.0) (2026-06-06)


### Features

* **search:** deterministic Wikidata entity-relation lookup (W3) ([aa96e3e](https://github.com/us/crw/commit/aa96e3e182fad6d8e2caf03628461515ca5aab7f))


### Bug Fixes

* **release:** sync Cargo.lock internal crate versions to 0.12.1 ([b5fc8a5](https://github.com/us/crw/commit/b5fc8a5b988401bb2ecca6fdd3be328d1ccd683a))

## [0.12.1](https://github.com/us/crw/compare/v0.12.0...v0.12.1) (2026-06-05)


### Bug Fixes

* **release:** bump internal dep pins and track them in release config ([0139ec2](https://github.com/us/crw/commit/0139ec247c7f328ef172646eac3de5e0f287c42a))
* **release:** sync Cargo.lock with bumped internal dep versions ([5c89d60](https://github.com/us/crw/commit/5c89d6037e32435a49cfd4fbdf1c2ba05ad83ae8))

## [0.12.0](https://github.com/us/crw/compare/v0.11.0...v0.12.0) (2026-06-05)


### Features

* **answer:** gated moat-hardening abstention (answer_guarded) ([7ef7f32](https://github.com/us/crw/commit/7ef7f32c085f4e01429b4afa6794c52836cdd4e6))
* **mcp:** emit structuredContent for crw_search; bump protocol to 2025-06-18 ([0cd9a4f](https://github.com/us/crw/commit/0cd9a4fa0e338683b75c5719bc3c54cca3b2dba6)), closes [#89](https://github.com/us/crw/issues/89)
* **search:** diagnose search config and name unreachable host ([#90](https://github.com/us/crw/issues/90)) ([25f9441](https://github.com/us/crw/commit/25f94410869e24cb79a7835e2f05627d0eb07351))
* **search:** pin SearXNG infoboxes/answers as structured sources (W0) ([554f18c](https://github.com/us/crw/commit/554f18ce4747057a04ec64f9f983faf46a48dee2))


### Bug Fixes

* **search:** use resolvable searxng host in docker config ([#90](https://github.com/us/crw/issues/90)) ([d966021](https://github.com/us/crw/commit/d9660219d23bdd4364940c97c9911dd31e73567b))

## [0.11.0](https://github.com/us/crw/compare/v0.10.0...v0.11.0) (2026-06-03)


### Features

* **api:** serve /openapi.json and /openapi-3.0.json from crw-server ([3dc79b4](https://github.com/us/crw/commit/3dc79b443b6a41c3f325865aaa6bccdf562fda49))
* **docs:** ship OpenAPI spec, SKILL.md, and agent-shell ([2145c97](https://github.com/us/crw/commit/2145c977463b8d5577e5cf81d3c4106ea20eddb4))
* **docs:** wave 1 — API surface unblock for AI agent citations ([9b28090](https://github.com/us/crw/commit/9b2809028cf8c1c666fd94cd9b11dcab50daa633))
* **docs:** wave 2 — 15-page glossary cluster for AIO citations ([14cd7e1](https://github.com/us/crw/commit/14cd7e1db3f70cbd9dd7da08818b25d1e8688c71))
* **extract:** wave 2 cache token telemetry + DeepSeek provider tag fix ([1b4f1aa](https://github.com/us/crw/commit/1b4f1aa4eec70657964864f8c7d134150b6e2354))
* **mcp,cli,docs:** snippet alias + agent-shell polish for benchmark wins ([3472d13](https://github.com/us/crw/commit/3472d1333dd5520a481e226543e6271d940c145f))
* **monitor:** add feature-gated self-host crw-monitor mode (M6) ([ff732f3](https://github.com/us/crw/commit/ff732f3a31a66cf97746e79f7e4017788841f94a))
* **monitor:** add stateless change-tracking diff engine + LLM judge ([a078081](https://github.com/us/crw/commit/a07808127762b6d2acf248de65f0cb9d17aad2d6))
* **monitor:** stateless change-tracking diff engine + LLM judge + self-host monitor ([dc432ce](https://github.com/us/crw/commit/dc432cef74e720afb4e8224bef7647212f220ed7))
* **renderer:** add chrome_proxy tier + antibot-driven failover ([0e37e30](https://github.com/us/crw/commit/0e37e307b7dbe2bb52b0e4ef5b190fd2c1ec0217))
* **search:** adaptive multi-round evidence-scout retrieval (gated) ([9dd3224](https://github.com/us/crw/commit/9dd32244eb3d072852f601ddfd538c019074c4b5))
* **search:** commit-policy answer prompt to cut over-abstention ([#71](https://github.com/us/crw/issues/71)) ([cac7b29](https://github.com/us/crw/commit/cac7b29cbc78f358b3d4cc508ad9d97e250f8483))
* **search:** gated calibrated-answer path to cut over-abstention ([#78](https://github.com/us/crw/issues/78)) ([a53225d](https://github.com/us/crw/commit/a53225d799082751dfe933b8fb3bae4c16d07a90))
* **search:** gated page-2 fallback for thin reranked answer pools ([#77](https://github.com/us/crw/issues/77)) ([2a7f0ac](https://github.com/us/crw/commit/2a7f0ac247666e9e360dad4bc0f26da247d4355e))
* **search:** gated synthesis temperature/seed for deterministic eval ([#81](https://github.com/us/crw/issues/81)) ([52a8c58](https://github.com/us/crw/commit/52a8c58edf3e81c84e8ca8317e46d8ac95a8bf94))
* **search:** multi-query expansion for the answer path (gated, default off) ([#73](https://github.com/us/crw/issues/73)) ([4e387af](https://github.com/us/crw/commit/4e387afc0f3e979ce21b30842539e7e1b9b774df))
* **search:** multi-variant query expansion for recall (gated) ([7bd093f](https://github.com/us/crw/commit/7bd093fa674c933b7c4206bbefb32cc2414bb471))
* **search:** passage-level relevance gate for the answer path (gated, off) ([#75](https://github.com/us/crw/issues/75)) ([43ac625](https://github.com/us/crw/commit/43ac625caf60d49fa6ca6bfa7fdd54ad8a12418e))
* **search:** RRF re-rank + junk/coverage/geo filter + query cleaning for answer path ([32efee6](https://github.com/us/crw/commit/32efee67ed4e180505de9e2aec05d489adc58a51))
* **search:** RRF re-rank + junk/coverage/geo filter + query cleaning for answer path ([682fa1c](https://github.com/us/crw/commit/682fa1ccbe26a0cd919a2181831ad1c73b530642))
* **search:** snippet-fallback (Pattern A) + bake calibrated-answer durable ([#79](https://github.com/us/crw/issues/79)) ([de1b1f1](https://github.com/us/crw/commit/de1b1f1eac4108095b3d6d7bdda97c035666102a))
* **search:** wave 4 R1+R2 — aggregated llmUsage + per-leg max_tokens (v0.11.0) ([3570f82](https://github.com/us/crw/commit/3570f82e0e1fe00e9851dc405506bdd2f0e04c01))
* **search:** wave 4 R1+R2 + bump 0.11.0 ([9ebd23d](https://github.com/us/crw/commit/9ebd23d9d658fb07700ffc4a3259fbe079763627))
* **v2:** add Firecrawl /v2 API surface ([f793ec0](https://github.com/us/crw/commit/f793ec09c8c95dad142022f9579adb4c4e1cceb6))


### Bug Fixes

* **antibot:** strip inline data-URIs before classifier deep scan ([6f1cbd2](https://github.com/us/crw/commit/6f1cbd20b98f73df099f72b7ad08e41acada2a7e))
* **browse:** address outbound hardening review feedback ([a3c2076](https://github.com/us/crw/commit/a3c2076ffdd8024579bf7ab97653816cb5bd3881))
* **browse:** harden outbound URL handling ([c370972](https://github.com/us/crw/commit/c37097253c7df89a5cedb3ddb79e5c9386f75b1b))
* **cli:** swap SearXNG default to 127.0.0.1 + actionable error hint ([618d41b](https://github.com/us/crw/commit/618d41b52c3fa0c971eb6c34ea98922f06ea094f))
* **docker:** include OpenAPI specs in crw-api build context ([f70c7af](https://github.com/us/crw/commit/f70c7af6486a82d6bd86c9a7c1054c410f045877))
* **docker:** include OpenAPI specs in crw-api build context ([0238138](https://github.com/us/crw/commit/0238138f832a507a70ed411d96ec0143cbb7333e))
* **docs:** add 2 missing Firecrawl-shape shims caught by sapient ([22b3d54](https://github.com/us/crw/commit/22b3d5482ca224d0eebd76a795ed8428f108d080))
* **extract:** accept deepseek/openai-compatible providers in structured extract ([2f0d86d](https://github.com/us/crw/commit/2f0d86d5245c24d388671299beb5acd76458c4ca))
* **search:** default reranker to the proven lexical core ([#69](https://github.com/us/crw/issues/69)) ([06585b6](https://github.com/us/crw/commit/06585b60abd2093288e520157369f16286fd2737))
* **search:** point engine at searxng-internal alias (search_rpc-only) ([#70](https://github.com/us/crw/issues/70)) ([110aee7](https://github.com/us/crw/commit/110aee729624b42d71b6f219f52dadd6d6bc6ddb))
* **v2:** batch status mutates state in place (no O(n^2) snapshot copy) ([c03d359](https://github.com/us/crw/commit/c03d359cfdfc2b2cf4d9603cccff7a08e6c54c69))
* **v2:** emit invalidURLs (not invalidUrls) on batch start ([611c54d](https://github.com/us/crw/commit/611c54ded77aaa962cb76ff504c11310c7005825))


### Performance

* **search:** calibrated answer top_n 8-&gt;5 (4x faster, accuracy holds) ([#80](https://github.com/us/crw/issues/80)) ([751f8ee](https://github.com/us/crw/commit/751f8ee160d28b84d352e533864ca4043793d294))

## [0.10.0](https://github.com/us/crw/compare/v0.9.1...v0.10.0) (2026-05-20)


### Features

* **detector:** add vendor-specific anti-bot block markers ([c88c508](https://github.com/us/crw/commit/c88c508fb90b166dfe3727fd5dfb4f1597e43667))
* **renderer:** add chrome_proxy as 4th fallback tier ([b4da4f7](https://github.com/us/crw/commit/b4da4f79bb4d0ed71c25f14aaae5137d00f8b26b))
* **renderer:** per-request country via CDP proxy auth ([11b4d32](https://github.com/us/crw/commit/11b4d32285ed8a4e6bee8f390c264f9fc0be1b1a))


### Bug Fixes

* **release:** harden npm publish + fix mcp-registry verifier ([9d4076f](https://github.com/us/crw/commit/9d4076fadd252a33e7887ee6e4925be8e6aa7d8e))
* **renderer:** detect CloudFront/WAF 403 as bot-wall ([7e058b2](https://github.com/us/crw/commit/7e058b2915eff8b36d1186013e0810b2290492f4))
* **renderer:** escalate JS tier on 4xx/5xx and vendor-detected blocks ([648c372](https://github.com/us/crw/commit/648c372ee5d52aed1459c22725be2e6d34d95afb))

## [0.9.1](https://github.com/us/crw/compare/v0.9.0...v0.9.1) (2026-05-16)


### Bug Fixes

* **release:** sync crw-cli internal dep versions with workspace ([26c528e](https://github.com/us/crw/commit/26c528e737c5ed136d3c6e72da36b9324363805f))

## [0.9.0](https://github.com/us/crw/compare/v0.8.3...v0.9.0) (2026-05-16)


### Features

* **cli:** add AI extraction flags and `crw setup --reset` ([912eea0](https://github.com/us/crw/commit/912eea0a1fa0db5a838560f2c25da44b3ee33d44))

## [0.8.3](https://github.com/us/crw/compare/v0.8.2...v0.8.3) (2026-05-15)


### Features

* **cli:** two-phase auto-fallback for `crw <url>` scrape ([a871e54](https://github.com/us/crw/commit/a871e544443673751974a8dc5ebb4f2b0eafd59f))
* **setup:** make config.toml the canonical source for `crw setup` ([b07c154](https://github.com/us/crw/commit/b07c1549932399a355d30e15632d424f0ad28b85))


### Miscellaneous

* release 0.8.2 ([38ae764](https://github.com/us/crw/commit/38ae7641b44d321150febc38eda530db3d572046))
* release 0.8.3 ([efba1b3](https://github.com/us/crw/commit/efba1b308d6ac3a5e7a5bbd3f132514bf631e86b))

## [0.8.2](https://github.com/us/crw/compare/v0.8.2...v0.8.2) (2026-05-15)


### Features

* **cli:** two-phase auto-fallback for `crw <url>` scrape ([a871e54](https://github.com/us/crw/commit/a871e544443673751974a8dc5ebb4f2b0eafd59f))
* **setup:** make config.toml the canonical source for `crw setup` ([b07c154](https://github.com/us/crw/commit/b07c1549932399a355d30e15632d424f0ad28b85))


### Miscellaneous

* release 0.8.2 ([38ae764](https://github.com/us/crw/commit/38ae7641b44d321150febc38eda530db3d572046))

## [0.8.2](https://github.com/us/crw/compare/v0.8.1...v0.8.2) (2026-05-14)


### Bug Fixes

* **release:** move crw-cli to unpublished and update dep versions ([7f121f6](https://github.com/us/crw/commit/7f121f6f731e7bfa311be48fa442e0049bbda16d))

## [0.8.1](https://github.com/us/crw/compare/v0.8.0...v0.8.1) (2026-05-14)


### Bug Fixes

* **cli:** mark crw-cli as publish=false to fix release ([3104cc5](https://github.com/us/crw/commit/3104cc5acec6d6a0307adbb5cc9897ce04417a16))

## [0.8.0](https://github.com/us/crw/compare/v0.7.1...v0.8.0) (2026-05-14)


### Features

* **cli:** add interactive setup wizard ([a5613b9](https://github.com/us/crw/commit/a5613b965d3444ab0ad214b976cbf6e56747e523))

## [0.7.1](https://github.com/us/crw/compare/v0.7.0...v0.7.1) (2026-05-12)


### Bug Fixes

* bump stale internal version pins to 0.7.0 ([#48](https://github.com/us/crw/issues/48)) ([0bec22a](https://github.com/us/crw/commit/0bec22a76e03f428e28281b30bb34364bf5e5edd))

## [0.7.0](https://github.com/us/crw/compare/v0.6.4...v0.7.0) (2026-05-12)


### Features

* LLM summary and search answer (BYOK) ([#45](https://github.com/us/crw/issues/45)) ([ffcc2a5](https://github.com/us/crw/commit/ffcc2a52cd273dc334dd46b663be24fd45df4711))

## [0.6.4](https://github.com/us/crw/compare/v0.6.3...v0.6.4) (2026-05-12)


### Features

* **renderer:** add bounded browser-context pool for Chrome tier ([#43](https://github.com/us/crw/issues/43)) ([69b4861](https://github.com/us/crw/commit/69b48610d269c37fa043bcd58855b3970f554f94))

## [0.6.3](https://github.com/us/crw/compare/v0.6.2...v0.6.3) (2026-05-12)


### Features

* **map:** drop action URLs and strip tracking params (closes [#40](https://github.com/us/crw/issues/40)) ([#41](https://github.com/us/crw/issues/41)) ([6d9ed39](https://github.com/us/crw/commit/6d9ed39f67e4d92cc51ca16ccc21e451c4bb0373))

## [0.6.2](https://github.com/us/crw/compare/v0.6.1...v0.6.2) (2026-05-10)


### Features

* **search:** add /v1/search endpoint backed by bundled SearXNG sidecar ([f4bd7f4](https://github.com/us/crw/commit/f4bd7f46db9f286e3c49be95a968951802a90710))


### Bug Fixes

* **antibot:** drop bare 'captcha'/'access denied' markers — false positives ([fae6c09](https://github.com/us/crw/commit/fae6c09537cf286bfb08cb9ebefab0c723c4160f))
* **crawl:** drop redundant `.into_iter()` for clippy 1.95 ([#39](https://github.com/us/crw/issues/39)) ([fb4032b](https://github.com/us/crw/commit/fb4032b86a5c0095e7e69b198ac2017aa7003000))
* **map:** WordPress sitemap-index timeout (closes [#33](https://github.com/us/crw/issues/33)) ([c3dfd6c](https://github.com/us/crw/commit/c3dfd6c66ff6bdbbaf3d2ce1646dbb9d7ac6dd5a))
* **release:** register crw-search crate in release manifest ([9074761](https://github.com/us/crw/commit/907476163c69c5fd8e421e5063686a750c10ce24))
* **search:** codex iteration-1 hardening — error mapping, resource bounds, container ([5acba7b](https://github.com/us/crw/commit/5acba7bbf1be2cc147e5c25ad9fca80e9bce757d))
* **search:** codex iteration-2 — error-body cap, per-source row budget, doc ([a440d6e](https://github.com/us/crw/commit/a440d6e4ae3b6ac0dc8decdead3efe04ad33bc43))
* **search:** codex iteration-3 — predicate-based well-formed filter ([4b4df3a](https://github.com/us/crw/commit/4b4df3a521cba31cd2a82f2d3595d726cb4b2c16))
* **search:** use real SearXNG image tag and add fallback secret_key ([be1f403](https://github.com/us/crw/commit/be1f403648d352bc68037b0c5ba208729b96d1fa))

## [0.6.1](https://github.com/us/crw/compare/v0.6.0...v0.6.1) (2026-05-09)


### Features

* **metrics:** cdp_pending_requests, cdp_live_connections, ([b5f7bec](https://github.com/us/crw/commit/b5f7bec28308e4f0094b7bbcbbecc5d2f734e385))
* **renderer:** live-connection registry + 60s telemetry sampler ([b5f7bec](https://github.com/us/crw/commit/b5f7bec28308e4f0094b7bbcbbecc5d2f734e385))
* **renderer:** target lifecycle metric + leaked detection ([b5f7bec](https://github.com/us/crw/commit/b5f7bec28308e4f0094b7bbcbbecc5d2f734e385))
* **server:** /ready endpoint with deep status code ([b5f7bec](https://github.com/us/crw/commit/b5f7bec28308e4f0094b7bbcbbecc5d2f734e385))


### Bug Fixes

* **release:** bulletproof publish pipeline and drop pdf feature ([8fcf2f6](https://github.com/us/crw/commit/8fcf2f656aabe1a8a05db7d6c21011e06959e184))
* **renderer:** invalidate cached chrome WS URL on connect failure ([b5f7bec](https://github.com/us/crw/commit/b5f7bec28308e4f0094b7bbcbbecc5d2f734e385))

## [0.6.0](https://github.com/us/crw/compare/v0.5.0...v0.6.0) (2026-05-09)


### Features

* **extract:** scale recall to 63.74% on 1000-URL benchmark ([5b85555](https://github.com/us/crw/commit/5b855554c5f7ba16981fbe2060e25cca4ba81686))
* **renderer:** add browserless/chromium opt-in stealth profile (+2.5pt) ([d2414c9](https://github.com/us/crw/commit/d2414c9cd89dc01447b9e52501aa26180ce7d326))
* **renderer:** chrome-stealth wiring + CDP discovery improvements ([6b2e77c](https://github.com/us/crw/commit/6b2e77c2a356ef8fc453560870985819ce75483a))
* **server,core,crawl:** plumb tier timeouts and recall pipeline ([7cbee43](https://github.com/us/crw/commit/7cbee43e5db319f0af39dddea07faccbf0cd25ee))


### Miscellaneous

* release 0.6.0 ([bd03a35](https://github.com/us/crw/commit/bd03a352922b293431e49722c052f90c945f1c56))

## [0.5.0](https://github.com/us/crw/compare/v0.4.2...v0.5.0) (2026-05-04)


### Features

* **core:** add deadline module and request/renderer config scaffolding ([5a4e69a](https://github.com/us/crw/commit/5a4e69ae605d15c0090f3d866db0f8f4fa23a715))
* **core:** thread end-to-end Deadline through scrape pipeline ([5991986](https://github.com/us/crw/commit/5991986cdac9756500dab40b8bf05ad454dbd21c))
* **crawl:** key per-domain rate limiter by eTLD+1 ([39c7954](https://github.com/us/crw/commit/39c7954881cfde47e34dad2eaa4141f1f10b1156))
* **crawl:** per-host concurrency cap on the eTLD+1 limiter ([274f462](https://github.com/us/crw/commit/274f462b2755a02fc2485bddc7ac8ad3fd11c0e3))
* **renderer:** add browserless/chromium opt-in stealth profile ([236f626](https://github.com/us/crw/commit/236f62682f29011a959bdef5a9770475a809f0a9))
* **renderer:** chrome nav-budget cap + truncated/deadline_exceeded flags ([c57cef8](https://github.com/us/crw/commit/c57cef8c6ad2ba2fefce7f4110685bc779359378))
* **renderer:** chrome request-paused interception pump (T27) ([13fcaa4](https://github.com/us/crw/commit/13fcaa4c5560f254d67682bff96ba24e39cdf13e))
* **renderer:** leak-through fallback when global breaker open & host clean ([86a9e36](https://github.com/us/crw/commit/86a9e36880f2dddcb3d7b7bd6c993825559cf487))
* **renderer:** outcome-aware breaker + extraction and stealth fixes ([86dd10f](https://github.com/us/crw/commit/86dd10fd014235cb9bd107e32c7cf6e04cb03367))
* **renderer:** own per-eTLD+1 host limiter in FallbackRenderer ([0577516](https://github.com/us/crw/commit/0577516bd41dc284f24cbaf3ed95544504ba50be))
* **renderer:** recover FC-wins URLs to reach 92% bench coverage ([ba12424](https://github.com/us/crw/commit/ba12424e44c34aa44bb8a41bc1f16d1dd87f498a))


### Bug Fixes

* **compose:** auto-restart and bound memory for renderer containers ([dd610cc](https://github.com/us/crw/commit/dd610ccae2579138d5438795e1d5ac441a0fafc3))
* **core:** emit meaningful Timeout value when deadline already expired ([607bb27](https://github.com/us/crw/commit/607bb27692686f3563af52ea721d7dfb800d0405))
* **crawl:** prioritize anti-bot detection over placeholder warning ([05aa933](https://github.com/us/crw/commit/05aa93358f3fa9826eb97db114bef06d1754dae3))
* escalate to JS renderer on HTTP failure and empty markdown ([9fc7934](https://github.com/us/crw/commit/9fc79344702e30be0555e63a02aa5377f15cca93))
* **mcp:** apply per-endpoint timeouts to proxy client ([741f1b2](https://github.com/us/crw/commit/741f1b245e064b267b4fb0dfb5487099bc86e2e4))
* **renderer:** enforce Deadline in HttpFetcher via tokio::time::timeout ([b1c4058](https://github.com/us/crw/commit/b1c4058f47eed204d413a51c56d8ae43f547ff63))
* **renderer:** keep larger thin-result HTML when stitching attempts ([8147236](https://github.com/us/crw/commit/8147236cc6b94d3c2db34f1128a687d9e110dc35))
* **renderer:** rescue 39 bench failures via UA, retry, and thin-content escalation ([ddacb49](https://github.com/us/crw/commit/ddacb49e92688c3a20c7f7fe32da58d83c620f31))
* **server:** classify anti-bot challenges as anti_bot, not no-markdown ([3ece4dd](https://github.com/us/crw/commit/3ece4dd5b5318f71fe3744fa9d09948afaa738de))


### Performance

* **renderer:** drop fixed 2s JS wait, rely on SPA selector poll ([cb043f7](https://github.com/us/crw/commit/cb043f7754f870df67a3a56e41a552ba7f7867f4))
* **renderer:** tighten tier timeouts and bump LP retry threshold ([3f93d60](https://github.com/us/crw/commit/3f93d6052251eb72abee20ea4992ca3cdfc7ddb4))
* **renderer:** widen breaker tolerance to 20 failures / 10s cooldown ([6525a84](https://github.com/us/crw/commit/6525a84c18e2c4fafa92cc0d29203310755d3ef1))


### Miscellaneous

* release 0.5.0 ([3987de1](https://github.com/us/crw/commit/3987de1b15b5d7605cc26645d14b74020c8eb7a9))

## [0.4.2](https://github.com/us/crw/compare/v0.4.1...v0.4.2) (2026-04-29)


### Features

* **core:** add render decision types and prometheus metrics scaffold ([e08682b](https://github.com/us/crw/commit/e08682b761822a7100e0f40cffe4cd4f3dcf2a5c))
* **renderer:** add per-host renderer preference cache ([21e41d1](https://github.com/us/crw/commit/21e41d1330bed255854824f55c3419a590a86411))
* **renderer:** track HTTP routing and warn on pinned-renderer failure ([3208d27](https://github.com/us/crw/commit/3208d277aa4c480c1257648dc86a7151dcfb8976))
* **renderer:** wire host preferences, circuit breakers, and CF detection ([0c53c64](https://github.com/us/crw/commit/0c53c645562c43a4f62aa22f1e7f603c42b3b3f3))


### Bug Fixes

* **core,renderer:** surface render metadata and harden host normalization ([ee4130b](https://github.com/us/crw/commit/ee4130b62467defb61c5b85bf267c767b3bd909a))
* **renderer:** correct failure classification and routing decisions ([4d684bd](https://github.com/us/crw/commit/4d684bdaa0cd1a27f011d73322099258a0f713be))
* **renderer:** probe lifecycle, RAII guard, breaker counter ([02044f5](https://github.com/us/crw/commit/02044f573cd6274231b3856cd799d7e74d61f9ba))

## [0.4.1](https://github.com/us/crw/compare/v0.4.0...v0.4.1) (2026-04-28)


### Features

* add per-request renderer field for scrape and crawl APIs ([#29](https://github.com/us/crw/issues/29)) ([f1e0b63](https://github.com/us/crw/commit/f1e0b63fd28be0ceb38342086a309f92bbbc1e53))
* **crw-browse:** add interactive browser MCP server with phase-2 tools ([e78879d](https://github.com/us/crw/commit/e78879db18c7c4b3df2a4984349a65b4493b1cda))
* honor renderer mode and force_js in config (fixes [#28](https://github.com/us/crw/issues/28)) ([b76e473](https://github.com/us/crw/commit/b76e473facbce08a841ef8bd9fdfac97a552a8fd))


### Bug Fixes

* detect failed JS renders and fail over to next renderer ([fca8fd5](https://github.com/us/crw/commit/fca8fd5cadb4fa3c96bf5a315f96ab6d1e63989c))
* **docs:** use absolute logo paths in site.config.js ([c5c9321](https://github.com/us/crw/commit/c5c93215561094a35038ab6af2b21e91c16199f4))
* **docs:** use absolute paths for logo and favicon assets ([cdb1451](https://github.com/us/crw/commit/cdb14517da6425c105b95749dec35bbc9e977f5e))

## [0.4.0](https://github.com/us/crw/compare/v0.3.6...v0.4.0) (2026-04-22)


### Features

* add crw-browse MCP server, SOCKS5 proxy, extract mcp-proto ([9a53753](https://github.com/us/crw/commit/9a53753baf6d87272bd2417fc87102a8ed34d41b))


### Miscellaneous

* release 0.4.0 ([e15fc74](https://github.com/us/crw/commit/e15fc74cf0dfc7c02ca7e6b82258aeff57f74f17))

## [0.3.6](https://github.com/us/crw/compare/v0.3.5...v0.3.6) (2026-04-21)


### Features

* **ci:** add Google Indexing API notification for docs changes ([3b5a340](https://github.com/us/crw/commit/3b5a3404e91a1d776275ac312ad08cad86339a98))
* **docs:** generate static HTML pages for SEO indexability ([7b321c0](https://github.com/us/crw/commit/7b321c0a26cea0da32d42e952f6327b468bdb099))


### Bug Fixes

* **ci:** trigger release workflow after release-please creates tag ([27f2b67](https://github.com/us/crw/commit/27f2b67d0b9db4f7b1bacc6c901e9c92131a3a95))
* **mcp:** bump npm optionalDependencies from 0.3.0 to 0.3.5 ([0e363e0](https://github.com/us/crw/commit/0e363e0fc512eb18bcb8284a9723b00f50e2dfd0))
* **renderer:** detect loading placeholders and poll for content stability ([d3b642b](https://github.com/us/crw/commit/d3b642b2736b4568fa8a3502e521b8bede60317f))

## [0.3.5](https://github.com/us/crw/compare/v0.3.4...v0.3.5) (2026-04-09)


### Features

* **mcp:** add crw_search tool for cloud/proxy mode ([7fe4a8e](https://github.com/us/crw/commit/7fe4a8e79aae9dfcd0b400c17f175af583a33eef))

## [0.3.4](https://github.com/us/crw/compare/v0.3.3...v0.3.4) (2026-04-09)


### Bug Fixes

* **config:** env var overrides not applied due to missing prefix_separator ([71c7ae5](https://github.com/us/crw/commit/71c7ae544bd74575cf30101190d65708934bcb1f)), closes [#18](https://github.com/us/crw/issues/18)

## [0.3.3](https://github.com/us/crw/compare/v0.3.2...v0.3.3) (2026-04-09)


### Features

* add APT/Debian package distribution ([c34b8e9](https://github.com/us/crw/commit/c34b8e93563c0f3f4b3fa1a1e395e6041e97766c))
* **renderer:** spawn all available browsers for multi-renderer fallback ([f546437](https://github.com/us/crw/commit/f546437568eb833684978793e5b79880f2710016))

## [0.3.2](https://github.com/us/crw/compare/v0.3.1...v0.3.2) (2026-04-08)


### Bug Fixes

* **cli:** auto-prepend https:// when no scheme provided ([1050606](https://github.com/us/crw/commit/105060644acb1ef930555869372f5413947ac194))

## [0.3.1](https://github.com/us/crw/compare/v0.3.0...v0.3.1) (2026-04-08)


### Features

* add llms.txt, SKILL.md, MCP init command, and docs UI improvements ([1b22d19](https://github.com/us/crw/commit/1b22d194ec9a8b8db8db39a1d44ce38a56716f5d))
* add one-line install script with auto platform detection ([6354f79](https://github.com/us/crw/commit/6354f7929896bb9a12eeebb9d5bf439731fac874))
* **docs:** add dark mode logo support and improve docs UI ([047df7b](https://github.com/us/crw/commit/047df7b46485d9cdec76b213db181dc0aa592511))
* **docs:** align design with SaaS site and update branding ([631d07c](https://github.com/us/crw/commit/631d07c66a34bcc71e8d2494a177182977886a8c))
* **docs:** unify docs into docs.fastcrw.com with Mintlify-style design ([4994998](https://github.com/us/crw/commit/4994998ae97924100e4415b90a5b78db3b8cf09e))
* **docs:** update URLs, dark mode, syntax highlighting, and benchmarks ([0678cdf](https://github.com/us/crw/commit/0678cdfde6a9de9b5fa56ec2c6256a63a0342317))
* release all 3 binaries, CLI auto-browser, README overhaul ([aa2950d](https://github.com/us/crw/commit/aa2950d564cb97f668c0c838713f612bffa33e32))
* update README banner with new logo ([bcba1ad](https://github.com/us/crw/commit/bcba1ad95e7ac1afd3066827f2327452b60c81f0))


### Bug Fixes

* crawl HTTP polling bug + SDK test suite + docs ([#16](https://github.com/us/crw/issues/16)) ([b6d8983](https://github.com/us/crw/commit/b6d898360cb2396683e9e82f778d2ee3b8455625))
* remove internal implementation detail from roadmap ([a5013f0](https://github.com/us/crw/commit/a5013f07f039615de5c5988e6bbf64629b56aa0e))

## [0.3.0](https://github.com/us/crw/compare/v0.2.2...v0.3.0) (2026-04-02)


### Features

* add search() method to Python SDK and docs ([591e3fe](https://github.com/us/crw/commit/591e3fed4bbd14b4470fd2f5cbc24c02f7543dba))

## [0.2.2](https://github.com/us/crw/compare/v0.2.1...v0.2.2) (2026-04-02)


### Bug Fixes

* **renderer:** escalate to JS renderer on HTTP 401/403 responses ([f515caa](https://github.com/us/crw/commit/f515caa2e315a06df9274967bdc3fb23dbafcbcf))
* use GitHub latest release instead of pinned version for binary download ([4afcb1a](https://github.com/us/crw/commit/4afcb1a4c67d4e9b36809ed32ce88b6a9fd4c342))

## [0.2.1](https://github.com/us/crw/compare/v0.2.0...v0.2.1) (2026-03-28)


### Bug Fixes

* make crw-mcp npm wrapper executable ([576a9eb](https://github.com/us/crw/commit/576a9eb19ae90bc677344045dd70fb96e8b938da))
* use latest tag in server.json OCI identifier ([7ec3b82](https://github.com/us/crw/commit/7ec3b82ab78aa2c7ff900d07400f8a2426cb955f))

## [0.2.0](https://github.com/us/crw/compare/v0.1.2...v0.2.0) (2026-03-28)


### Features

* add MCP Registry support for official server discovery ([154b9f5](https://github.com/us/crw/commit/154b9f520015260d012ebf899513c3af1f9dfe3d))

## [0.1.2](https://github.com/us/crw/compare/v0.1.1...v0.1.2) (2026-03-27)


### Bug Fixes

* vendor pdf-inspector as crw-pdf for crates.io publishability ([3f7681d](https://github.com/us/crw/commit/3f7681dde0b78ff2c0c11d232d21a714edb94d75))

## [0.1.1](https://github.com/us/crw/compare/v0.1.0...v0.1.1) (2026-03-26)


### Bug Fixes

* skip already-published crates without masking real errors ([010649c](https://github.com/us/crw/commit/010649c522e4e49edcf51873d4c1065e08d510b1))

## [0.1.0](https://github.com/us/crw/compare/v0.0.14...v0.1.0) (2026-03-26)


### Features

* add PDF extraction support via pdf-inspector ([06dd5bf](https://github.com/us/crw/commit/06dd5bf89caf004929f22d41d00f8a297d09b825))

## [0.0.14](https://github.com/us/crw/compare/v0.0.13...v0.0.14) (2026-03-25)


### Features

* **mcp:** auto-download LightPanda binary for zero-config JS rendering ([41f443b](https://github.com/us/crw/commit/41f443b885326401b653cfcba0054cb943672ca6))
* **mcp:** auto-spawn headless Chrome for JS rendering in embedded mode ([9a6b0ae](https://github.com/us/crw/commit/9a6b0ae3f16399f8f9f233109e431f74a882d973))


### Bug Fixes

* **ci:** move crw-mcp to Tier 4 in release workflow and add workflow_dispatch ([d7584a8](https://github.com/us/crw/commit/d7584a82c0dd4ac0c6cd8b169b19939d92eb4e95))

## [0.0.13](https://github.com/us/crw/compare/v0.0.12...v0.0.13) (2026-03-24)


### Features

* **mcp:** add embedded mode — self-contained MCP server, no crw-server needed ([75e5450](https://github.com/us/crw/commit/75e54504487f24ee30c0272bb83eb9aab807a284))


### Bug Fixes

* **ci:** switch release-please to simple type for Rust workspace support ([51cd420](https://github.com/us/crw/commit/51cd420ab77e4bd58bf1a6a7ab0c28287896a0b7))

## v0.0.12

- **Readability drill-down** — when `<main>` or `<article>` wraps >90% of body, the extractor now searches inside for narrower content elements (`.main-page-content`, `.article-content`, `.entry-content`, etc.) instead of discarding. Fixes MDN pages returning 35 chars and StackOverflow returning only the question
- **Base64 image stripping** — `data:` URI images are removed in both HTML cleaning (lol_html) and markdown post-processing (regex safety net). Eliminates massive base64 blobs from Reddit and similar sites
- **Select/dropdown removal** — `<select>` elements removed in `onlyMainContent` mode; dropdown/city-selector/location-selector noise patterns added. Fixes Hürriyet city dropdown leaking into content
- **Extended scored selectors** — added `.main-page-content`, `.js-post-body`, `.s-prose`, `#question`, `.page-content`, `#page-content`, `[role="article"]` for better MDN, StackOverflow, and generic site coverage
- **Smarter fallback chain** — when primary extraction produces too-short markdown, both fallbacks (cleaned HTML and basic clean) are tried and the longer result is picked, instead of short-circuiting on non-empty but insufficient content

## v0.0.11

- **Stealth anti-bot bypass** — automatic stealth JS injection via `Page.addScriptToEvaluateOnNewDocument` before every CDP navigation. Spoofs `navigator.webdriver`, Chrome runtime object, plugins array, languages, permissions API, iframe `contentWindow`, and `toString()` proxy to bypass Cloudflare, PerimeterX, and other bot detection systems
- **Cloudflare challenge auto-retry** — detects Cloudflare JS challenge pages ("Just a moment", `cf-browser-verification`, `challenge-platform`) after page load and polls up to 3 times at 3-second intervals for non-interactive challenges to auto-resolve
- **HTTP → CDP auto-escalation** — `FallbackRenderer::fetch()` in auto mode now checks HTTP responses for anti-bot challenge signatures and automatically escalates to JS rendering when detected, instead of returning the challenge HTML
- **Chrome failover in Docker** — full automatic failover chain: HTTP → LightPanda → Chrome. Added `chromedp/headless-shell` as a Docker Compose sidecar service with 2GB shared memory. If LightPanda crashes on complex SPAs (React, Angular), Chrome handles the render
- **Chrome WS URL auto-discovery** — CDP renderer resolves Chrome DevTools WebSocket URL via the `/json/version` HTTP endpoint with `Host: localhost` header (required for chromedp/headless-shell's socat proxy). Uses `OnceCell` for lazy one-time resolution
- **Proxy configuration docs** — expanded proxy config comments with examples for HTTP, SOCKS5, and residential proxy providers (IPRoyal, Oxylabs, Smartproxy)
- **Raw string delimiter fix** — fixed `markdown.rs` test that used `r#"..."#` with a string containing `"#`, changed to `r##"..."##`

## v0.0.10 / v0.0.9

- **Crawl cancel endpoint** — `DELETE /v1/crawl/{id}` cancels a running crawl job via `AbortHandle` and returns `{ success: true }`
- **API rate limiting** — token-bucket rate limiter (configurable `rate_limit_rps`, default 10). Returns 429 with `error_code: "rate_limited"` when exceeded
- **Machine-readable error codes** — all error responses now include an `error_code` field (e.g. `"invalid_url"`, `"http_error"`, `"rate_limited"`, `"not_found"`)
- **Map response envelope** — `/v1/map` now returns `{ success, data: { links } }` instead of `{ success, links }` for consistency with other endpoints
- **Fenced code blocks** — indented code blocks (4-space) are post-processed into fenced (```) blocks for better LLM/RAG compatibility
- **Sphinx footer cleanup** — `"footer"` added to exact-token noise patterns, catching `<div class="footer">` in Sphinx/documentation sites
- **`renderedWith: "http"`** — HTTP-only fetches now report `rendered_with: "http"` in metadata instead of `null`
- **405 JSON responses** — all routes now have `.fallback(method_not_allowed)` returning structured JSON with `error_code: "method_not_allowed"` instead of empty bodies
- **Anchor link cleanup** — empty anchor links (`[](#id)`, `[¶](#id)`) and pilcrow/section signs stripped from Markdown output
- **`role="contentinfo"` cleanup** — elements with ARIA roles `contentinfo`, `navigation`, `banner`, `complementary` removed during cleaning
- **Tiny chunk merging** — topic chunking merges heading-only chunks (<50 chars) with the next chunk to improve RAG embedding quality

## v0.0.8

- **Wikipedia / MediaWiki onlyMainContent fix** — `onlyMainContent: true` now correctly extracts article text from Wikipedia pages (~49% size reduction). Previously the `<html>` element's `class="vector-toc-available"` matched the `"toc"` noise pattern via substring, removing the entire page
- **3-tier noise pattern matching** — noise class/id matching now uses substring (long patterns), exact-token (short/ambiguous: `toc`, `share`, `social`, `comment`, `related`), and prefix (`ad-`, `ads-`) matching to avoid false positives
- **Structural element guard** — noise handler never removes `<html>`, `<head>`, `<body>`, or `<main>` elements
- **Re-clean after readability** — readability output is re-cleaned to strip residual noise (infobox, navbox, catlinks) that survives inside broad containers
- **Wikipedia-aware readability** — added `.mw-parser-output`, `#mw-content-text`, `#bodyContent` to scored selectors; priority/scored selectors that wrap >90% of body are skipped
- **BYOK LLM extraction** — per-request `llmApiKey`, `llmProvider`, `llmModel` fields for bring-your-own-key structured extraction without server config
- **JSON format validation** — `formats: ["json"]` without `jsonSchema` now returns a 400 error instead of a warning
- **Block detection skip** — pages >50 KB skip interstitial/block detection (no more false "blocked by anti-bot" on Wikipedia)
- **Null byte URL rejection** — URLs with `%00` or null bytes rejected at validation
- **Request timeout** — default timeout bumped from 60s to 120s
- **Dockerfile fix** — corrected `cargo build` flags, added `config.docker.toml`

## v0.0.7

- **`success: false` on 4xx targets** — scraping a 403/404/429 target with minimal body now correctly returns `success: false` with error details, instead of `success: true` with a warning. Targets with real content (custom error pages) still return `success: true` with a warning
- **JS renderer fallback warning** — when `renderJs: true` is requested but no CDP renderer is available, the response now includes `rendered_with: "http_only_fallback"` and a warning instead of silently falling back
- **CDP health check** — `is_available()` now runs a real `Browser.getVersion` command instead of just testing the WebSocket connection
- **Specific error messages** — unknown formats now return descriptive errors (e.g., `"Unknown format 'extract'. Valid formats: ..."`) instead of generic 422
- **`"extract"` format alias** — `formats: ["extract"]` and `formats: ["llm-extract"]` are now accepted as aliases for `"json"` (Firecrawl compatibility)
- **Chunk dedup by default** — deduplication is now enabled by default for all chunking strategies; separator-only chunks (`---`, `***`) are filtered out
- **Chunk relevance scores** — chunks now return `{ content, score, index }` objects instead of plain strings when a query is provided
- **Map timeout** — `/v1/map` accepts a `timeout` parameter (default 120s, max 300s) to prevent 502s on large sites
- **Stealth + JS rendering fix** — `stealth: true` with `renderJs: true` no longer bypasses CDP; the shared renderer is used with stealth headers injected
- **BM25 NaN guard** — prevents `NaN` scores when all chunks are empty

## v0.0.6

- **Crate READMEs on crates.io** — all 7 crates now have detailed README documentation visible on their crates.io pages, with usage examples, API docs, and installation instructions

## v0.0.5

- **`crw-cli` now on crates.io** — install the standalone CLI with `cargo install crw-cli` and scrape URLs without running a server
- **Parallelized release workflow** — crate publishing uses tiered parallelism, cutting release time by ~2.25 minutes
- **CLI and MCP install docs** — README now includes `cargo install` instructions for both `crw-cli` and `crw-mcp`

## v0.0.4

- **Hardened rendering and warning semantics** — improved reliability of the rendering pipeline and warning detection logic
- **XPath output escaping** — XPath extraction results are now properly escaped to prevent injection
- **Broadened status warnings** — expanded HTTP status code range that triggers warning metadata
- **Capped interstitial scan** — bounded interstitial page detection to avoid excessive scanning
- **Clippy cleanup** — simplified status code checks for cleaner, idiomatic Rust

## v0.0.3

- **Warning-aware target handling** — 4xx and anti-bot targets now return `success: true` with `warning` and `metadata.statusCode`
- **More reliable JS rendering** — CDP navigation now waits for real page lifecycle completion before applying `waitFor`
- **Stealth decompression fix** — gzip and brotli responses decode cleanly instead of leaking garbled binary payloads
- **Crawl compatibility** — `limit`, `maxPages`, and `max_pages` now normalize to the same crawl cap
- **XPath and chunking fixes** — XPath returns all matches, chunk overlap/dedupe is supported, and scorer rank order is preserved

## v0.0.2

- **CSS selector & XPath** — target specific DOM elements before Markdown conversion (`cssSelector`, `xpath`)
- **Chunking strategies** — split content into topic, sentence, or regex-delimited chunks for RAG pipelines (`chunkStrategy`)
- **BM25 & cosine filtering** — rank chunks by relevance to a query and return top-K results (`filterMode`, `topK`)
- **Better Markdown** — switched to `htmd` (Turndown.js port): tables, code block languages, nested lists all render correctly
- **Stealth mode** — rotate User-Agent from a built-in Chrome/Firefox/Safari pool and inject 12 browser-like headers (`stealth: true`)
- **Per-request proxy** — override the global proxy on a per-request basis (`proxy: "http://..."`)
- **Rate limit jitter** — randomized delay between requests to avoid uniform traffic fingerprinting
- **`crw-server setup`** — one-command JS rendering setup: downloads LightPanda, creates `config.local.toml`

## v0.0.1

- **Firecrawl-compatible REST API** — `/v1/scrape`, `/v1/crawl`, `/v1/map` with identical request/response format
- **6 output formats** — markdown, HTML, cleaned HTML, raw HTML, plain text, links, structured JSON
- **LLM structured extraction** — JSON schema in, validated structured data out (Anthropic tool_use + OpenAI function calling)
- **JS rendering** — auto-detect SPAs via heuristics, render via LightPanda, Playwright, or Chrome (CDP)
- **BFS crawler** — async crawl with rate limiting, robots.txt, sitemap support, concurrent jobs
- **MCP server** — built-in stdio + HTTP transport for Claude Code and Claude Desktop
- **SSRF protection** — private IPs, cloud metadata, IPv6, dangerous URI filtering
- **Docker ready** — multi-stage build with LightPanda sidecar
