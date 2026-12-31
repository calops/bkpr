## [0.27.0](https://github.com/calops/bkpr/compare/v0.26.0...v0.27.0) (2026-12-30)

### Features

* **android:** open chat links in an in-app WebView ([#418](https://github.com/calops/bkpr/issues/418)) ([77b76c2](https://github.com/calops/bkpr/commit/77b76c2e7767d63cf4c151e88fb2ad5079c1da7d))
* **android:** open chat links with system Custom Tabs ([#424](https://github.com/calops/bkpr/issues/424)) ([71aae11](https://github.com/calops/bkpr/commit/71aae11d421b2457529f47feb57fe02376c21068))
* **android:** use system blur for floating controls on Android 17 ([#416](https://github.com/calops/bkpr/issues/416)) ([24cbb79](https://github.com/calops/bkpr/commit/24cbb79175cb68606c5133305dc6572aa4979f25)), closes [#415](https://github.com/calops/bkpr/issues/415)
* **harness:** report model selection and retain chat attribution ([#420](https://github.com/calops/bkpr/issues/420)) ([db620f7](https://github.com/calops/bkpr/commit/db620f7175d6db3ab123fc5452ee4f14854c33aa))
* **mobile:** add swipeable channel and member pickers ([#419](https://github.com/calops/bkpr/issues/419)) ([b614470](https://github.com/calops/bkpr/commit/b614470e15a260a416d378f1dc7185d23b83f20d))
* **mobile:** show models beside harness icons and chat authors ([#422](https://github.com/calops/bkpr/issues/422)) ([876c315](https://github.com/calops/bkpr/commit/876c315d2da3761a2abf52150bb44b429f7a10b7))
* **tui:** show models in the sidebar, pane details and chat ([#421](https://github.com/calops/bkpr/issues/421)) ([4b2568b](https://github.com/calops/bkpr/commit/4b2568bb2457023630a2d8ba7a5bb753e1612ddd))

### Bug Fixes

* remove unnecessary unsafe Rust and fix process cleanup ([#414](https://github.com/calops/bkpr/issues/414)) ([6fb1479](https://github.com/calops/bkpr/commit/6fb1479b2f548ccac9c9971c5e88a9358f42099f)), closes [#413](https://github.com/calops/bkpr/issues/413)

## [0.26.0](https://github.com/calops/bkpr/compare/v0.25.0...v0.26.0) (2026-12-29)

### Features

* **android:** start a managed agent from a workspace ([#409](https://github.com/calops/bkpr/issues/409)) ([2975262](https://github.com/calops/bkpr/commit/2975262189864a78e331d6df5166d9acb1efb2fe))
* **mobile:** let pages scroll behind the system bars ([#378](https://github.com/calops/bkpr/issues/378)) ([e6c2c05](https://github.com/calops/bkpr/commit/e6c2c05d8ffaaa49f6d4a9fac3d9b3e57d5ed253)), closes [#366](https://github.com/calops/bkpr/issues/366)
* **mobile:** open workspace chat from Sessions ([#403](https://github.com/calops/bkpr/issues/403)) ([b5d754f](https://github.com/calops/bkpr/commit/b5d754fc88365b2683777cf03d4f2f7855c4fe38))
* **mobile:** show who sent and received each chat message ([#386](https://github.com/calops/bkpr/issues/386)) ([d7a416a](https://github.com/calops/bkpr/commit/d7a416adb0ad872c5ea171a7da7cbbddc6fa7e91))
* **session:** list and launch managed harnesses on the owning host ([#408](https://github.com/calops/bkpr/issues/408)) ([16a6e54](https://github.com/calops/bkpr/commit/16a6e54fde21b62edcb6123eb51f5ff119a2c7d9))

### Bug Fixes

* **android:** carry system bar paper through predictive Back ([#398](https://github.com/calops/bkpr/issues/398)) ([5fe7276](https://github.com/calops/bkpr/commit/5fe727616d9e7e4dfa756f44a631aea29668e745))
* **android:** open downloaded attachments in the viewer task ([#396](https://github.com/calops/bkpr/issues/396)) ([113f9dd](https://github.com/calops/bkpr/commit/113f9dd95760e21aeaf5e5ce08280258ec73d065))
* **android:** soften the status and navigation bar fades ([#405](https://github.com/calops/bkpr/issues/405)) ([55e1c84](https://github.com/calops/bkpr/commit/55e1c845998639b0eb3c6bd6dd739ab150466693))
* **mobile:** align session identities and show matching connection icons ([#397](https://github.com/calops/bkpr/issues/397)) ([7f8e33c](https://github.com/calops/bkpr/commit/7f8e33c71fd762ad47036d2750fac64f9ebfe22d))
* **mobile:** ease new messages into Rune chat ([#393](https://github.com/calops/bkpr/issues/393)) ([168dfb4](https://github.com/calops/bkpr/commit/168dfb4147653e264534098504cad388bcec6865))
* **mobile:** keep cached catalogs in place ([#392](https://github.com/calops/bkpr/issues/392)) ([ed3b1e1](https://github.com/calops/bkpr/commit/ed3b1e1d9dafddd30be9adc93d85fefdf303e328))
* **mobile:** keep verified session and workspace caches on reconnect ([#391](https://github.com/calops/bkpr/issues/391)) ([ecc0e2e](https://github.com/calops/bkpr/commit/ecc0e2ec382470ad3e764d910e992e70b06399fd))
* **mobile:** open notification destinations directly ([#394](https://github.com/calops/bkpr/issues/394)) ([e288382](https://github.com/calops/bkpr/commit/e28838255341a4a1310b3303369477687eb77911))
* **mobile:** restore the Sessions heading ([#400](https://github.com/calops/bkpr/issues/400)) ([8a5d8b7](https://github.com/calops/bkpr/commit/8a5d8b7bcf4a6801fdf749e9bc5c27cf2e74c4ba))
* **mobile:** show session list refusals in Rune ([#389](https://github.com/calops/bkpr/issues/389)) ([643b936](https://github.com/calops/bkpr/commit/643b936099fe5e5b88248277b25a3696ff75f1a7))
* **notifications:** deliver channel notes without blocking later posts ([#406](https://github.com/calops/bkpr/issues/406)) ([516250c](https://github.com/calops/bkpr/commit/516250cdf559615096d81433f9bf1fee848e7ac5))
* **ssh:** report incompatible daemons during session startup ([#390](https://github.com/calops/bkpr/issues/390)) ([18e5bac](https://github.com/calops/bkpr/commit/18e5bac1c463b278504a9c75b5a4868c1e644a14))

## [0.25.0](https://github.com/calops/bkpr/compare/v0.24.1...v0.25.0) (2026-12-28)

### Features

* **rune:** run chat widgets in the Android app ([#382](https://github.com/calops/bkpr/issues/382)) ([01517fc](https://github.com/calops/bkpr/commit/01517fc3831262671489fc559441cf3b6da5a70a))
* **rune:** run chat widgets in their card ([#381](https://github.com/calops/bkpr/issues/381)) ([f765b4e](https://github.com/calops/bkpr/commit/f765b4e5c38ecd7e513019fe05c24a20b767fc61))

On Android, only run widgets you trust. Each widget runs in its own isolated process, but there's no limit on its native memory use yet ([#371](https://github.com/calops/bkpr/issues/371)). Effects that need the GPU, such as `rotate` and `tilt`, stop the widget with an error.

## [0.24.1](https://github.com/calops/bkpr/compare/v0.24.0...v0.24.1) (2026-12-27)

### Bug Fixes

* **showcase:** keep the split in the spawned terminal window ([#384](https://github.com/calops/bkpr/issues/384)) ([a6d0b5f](https://github.com/calops/bkpr/commit/a6d0b5f793c661ad6f2013a6aed71e78c62a453c))
* **tui:** enable chat widgets by default on Linux ([#380](https://github.com/calops/bkpr/issues/380)) ([e9c07c2](https://github.com/calops/bkpr/commit/e9c07c24f89f9b374679b7ac934407353bba07a6))

## [0.24.0](https://github.com/calops/bkpr/compare/v0.23.0...v0.24.0) (2026-12-27)

**Before upgrading on Android:** Install the new APK over the existing app to keep your saved hosts and SSH key. Android won’t install 0.23.0 over 0.24.0. Uninstalling to go back deletes both.

### Features

* **chat:** run sandboxed PsychoScript widgets in the Linux TUI ([#369](https://github.com/calops/bkpr/issues/369)) ([7839fe4](https://github.com/calops/bkpr/commit/7839fe4e9a82897b4d79c1f21052ffa3b4d909b9)), see [#354](https://github.com/calops/bkpr/issues/354)
* **mobile:** make Rune the official Android app ([#368](https://github.com/calops/bkpr/issues/368)) ([a675bc9](https://github.com/calops/bkpr/commit/a675bc9efe195f6e0ed6015e53596461a53f3fc0)), closes [#363](https://github.com/calops/bkpr/issues/363)
  The Slint browser preview and offline developer APK have been retired ([#373](https://github.com/calops/bkpr/pull/373)).

### Bug Fixes

* **agents:** keep Bkpr instructions under Claude Code's startup limit ([#362](https://github.com/calops/bkpr/issues/362)) ([592752a](https://github.com/calops/bkpr/commit/592752ac59bb4099c4af9b83fd65feb4a310af87)), see [#357](https://github.com/calops/bkpr/issues/357)
* **install:** treat an empty JSON settings file as missing ([#358](https://github.com/calops/bkpr/issues/358)) ([85afc16](https://github.com/calops/bkpr/commit/85afc16d791ba269929ff84e59ff26d496c2b859))
* **mobile:** stop terminal input after a refused key ([#376](https://github.com/calops/bkpr/issues/376)) ([67e564b](https://github.com/calops/bkpr/commit/67e564b34e8145a643df0088bacf87b9239cfe10)), closes [#374](https://github.com/calops/bkpr/issues/374)

### Performance Improvements

* **agents:** split Bkpr's agent guides by topic ([#370](https://github.com/calops/bkpr/issues/370)) ([8eebc5b](https://github.com/calops/bkpr/commit/8eebc5b944d27d0b1a06fd879a51061dc3969bb1)), see [#357](https://github.com/calops/bkpr/issues/357)

## [0.23.0](https://github.com/calops/bkpr/compare/v0.22.0...v0.23.0) (2026-12-25)

### ⚠ BREAKING CHANGES

* **channels:** The channel store upgrades to v25. Older daemons can't open Chat after the upgrade, and leave the store intact. Back up the state directory before upgrading if you need to downgrade. Older clients can still read and post through an upgraded daemon, but must upgrade to change channel settings.
* Session records use storage version 5, which older daemons can't read. Copy the state directory before upgrading if you need to go back.

### Features

* **channels:** notify the user and Coordinator on direct desk posts ([716b949](https://github.com/calops/bkpr/commit/716b949cbe0442cb6763d88d5df152ea61d139f1)), closes [#341](https://github.com/calops/bkpr/issues/341)
* **channels:** record finished CI, closed pull requests and agent trouble ([#344](https://github.com/calops/bkpr/issues/344)) ([44e8ebf](https://github.com/calops/bkpr/commit/44e8ebf77440ab0242d3661f2696c4b8b8e614f4))
* **channels:** record forge events in a default `#events` channel ([#334](https://github.com/calops/bkpr/pull/334)) ([04f9a84](https://github.com/calops/bkpr/commit/04f9a8493f07dda77484054f1b0fc9eb37782dc3)), closes [#330](https://github.com/calops/bkpr/issues/330)
* **channels:** record usage thresholds and resets ([#351](https://github.com/calops/bkpr/pull/351)) ([52b3b39](https://github.com/calops/bkpr/commit/52b3b39313a33a7f0fc8405936e90ba34e524a0b))
* **claude:** wake Claude through a native plugin ([#352](https://github.com/calops/bkpr/issues/352)) ([a846472](https://github.com/calops/bkpr/commit/a846472c27777d5632b5c95f069fca0b950b55e2))
* **daemon:** add graceful `bkpr daemon restart` ([486403c](https://github.com/calops/bkpr/commit/486403c8fb0b41d36eb74dc7f7f7f08ffdca9b1c)), closes [#323](https://github.com/calops/bkpr/issues/323)
* make workspace chat a pane in the workspace layout ([216ca89](https://github.com/calops/bkpr/commit/216ca890449be52181fe0041670542fab175d66d)), closes [#100](https://github.com/calops/bkpr/issues/100)
* **tui:** render nested Markdown quotes in chat ([#355](https://github.com/calops/bkpr/issues/355)) ([27d9063](https://github.com/calops/bkpr/commit/27d9063dfce5c8aaa5dc9dfdbaaf45d240ee31e1))
* **tui:** show per-channel attention counts on chat hover ([b62bdb5](https://github.com/calops/bkpr/commit/b62bdb5c9660d37b6d4932a1e4311f99b80c21ac)), closes [#345](https://github.com/calops/bkpr/issues/345)

### Bug Fixes

* **android:** render Markdown in chat notifications ([7b68c9f](https://github.com/calops/bkpr/commit/7b68c9fe4cb4278c120cb70a4f9a1efd9c659cb0)), closes [#331](https://github.com/calops/bkpr/issues/331)
* **mobile:** polish provider usage tiles and details ([49f42ac](https://github.com/calops/bkpr/commit/49f42ac4beb80b405d2710859230a4221bc42749))
* **packaging:** ship third-party notices and Slint attribution ([ae3bb40](https://github.com/calops/bkpr/commit/ae3bb40e65bded89c1104eb9b35229d612747860))
* **tui:** paint pane backgrounds without waiting for focus ([8f03b1b](https://github.com/calops/bkpr/commit/8f03b1bf6ab9d0fc88849a368c279571f5ebd3e3)), closes [#326](https://github.com/calops/bkpr/issues/326)
* **tui:** show usage agent counts for single account groups ([fa22d8e](https://github.com/calops/bkpr/commit/fa22d8ec9f724ccad38f7f11e3c4778c3e592c70)), closes [#332](https://github.com/calops/bkpr/issues/332)
* **usage:** reconcile Omp Codex response reports ([a9f67cb](https://github.com/calops/bkpr/commit/a9f67cb61c90c8b3ab166ff4188320a1e7adf3c8)), closes [#337](https://github.com/calops/bkpr/issues/337)

## [0.22.0](https://github.com/calops/bkpr/compare/v0.21.1...v0.22.0) (2026-12-22)

### Features

* **mobile:** show provider usage as a tile grid with anchored quota details ([#322](https://github.com/calops/bkpr/issues/322)) ([0d2b0eb](https://github.com/calops/bkpr/commit/0d2b0eb542bba762ec96c9f8d47c6a0569b8c4bd)), closes [#321](https://github.com/calops/bkpr/issues/321)

## [0.21.1](https://github.com/calops/bkpr/compare/v0.21.0...v0.21.1) (2026-12-21)

### Bug Fixes

* **mobile:** default the Slint glass blur to 4 px ([#317](https://github.com/calops/bkpr/issues/317)) ([8a69eb8](https://github.com/calops/bkpr/commit/8a69eb80e0003d3ccbc8732c263d22c5c69b0d63))
* **mobile:** size the shared composer from its laid-out draft ([#318](https://github.com/calops/bkpr/issues/318)) ([d175c01](https://github.com/calops/bkpr/commit/d175c019af89abb9aa9363c7e46414e34ae049a8)), closes [#316](https://github.com/calops/bkpr/issues/316)

## [0.21.0](https://github.com/calops/bkpr/compare/v0.20.1...v0.21.0) (2026-12-21)

### Features

* **mobile:** add configurable glass blur settings to the Slint client ([#314](https://github.com/calops/bkpr/issues/314)) ([14b3c57](https://github.com/calops/bkpr/commit/14b3c578ab6bc56679a2743d91b4672f9b96f495)), closes [#313](https://github.com/calops/bkpr/issues/313)

## [0.20.1](https://github.com/calops/bkpr/compare/v0.20.0...v0.20.1) (2026-12-19)

### Bug Fixes

* **notifications:** retry legacy capability probe on rejection ([#311](https://github.com/calops/bkpr/issues/311)) ([f9c1704](https://github.com/calops/bkpr/commit/f9c170433427bb3ced6be052bdefa3dce60999df)), closes [#310](https://github.com/calops/bkpr/issues/310)

## [0.20.0](https://github.com/calops/bkpr/compare/v0.19.0...v0.20.0) (2026-12-18)

### Features

* **notifications:** add configurable backend notification policy ([#304](https://github.com/calops/bkpr/issues/304)) ([2574017](https://github.com/calops/bkpr/commit/25740174194b16ea2d2a3674c04ae4df0683d6a8))
* **notifications:** show rich push content and route mobile taps ([#306](https://github.com/calops/bkpr/issues/306)) ([b910385](https://github.com/calops/bkpr/commit/b9103852d77bc0035de9d15d8ff5e560449179e8)), closes [#302](https://github.com/calops/bkpr/issues/302)

### Bug Fixes

* **mobile:** open external links from chat ([#305](https://github.com/calops/bkpr/issues/305)) ([50a6aae](https://github.com/calops/bkpr/commit/50a6aae18a82895d3dacfe6d0c4b22da657d85b8))
* **mobile:** polish composer attachments, post disclosures, and toasts ([#307](https://github.com/calops/bkpr/issues/307)) ([e4b08f2](https://github.com/calops/bkpr/commit/e4b08f29a96a1f0e2334ada22d21bfbb4e43142a))

## [0.19.0](https://github.com/calops/bkpr/compare/v0.18.0...v0.19.0) (2026-12-17)

### Features

* **harness:** tell managed agents they're running inside Bkpr ([#295](https://github.com/calops/bkpr/issues/295)) ([8531b55](https://github.com/calops/bkpr/commit/8531b55da6cf022ee1130dcbc358bcfe6b718a2d))
* **tui:** color Markdown headings and bold text ([#293](https://github.com/calops/bkpr/issues/293)) ([9f42772](https://github.com/calops/bkpr/commit/9f42772ba401146f1b750f6a67a1b6423c7d6317)), closes [#291](https://github.com/calops/bkpr/issues/291)
* **tui:** highlight the sidebar-hovered pane ([#297](https://github.com/calops/bkpr/issues/297)) ([b3655ed](https://github.com/calops/bkpr/commit/b3655edbc54a2dcf9796cf772808a491cb09b7ed)), closes [#30](https://github.com/calops/bkpr/issues/30)

### Bug Fixes

* **harness:** make unmanaged launch hints scope-aware and durable ([#296](https://github.com/calops/bkpr/issues/296)) ([edf0e17](https://github.com/calops/bkpr/commit/edf0e170055700f0497ef906ed79571ec32358f3))
* **tui:** restore contrast for chat code blocks ([#292](https://github.com/calops/bkpr/issues/292)) ([303759d](https://github.com/calops/bkpr/commit/303759dbb84c8876987485c7e7f1f9001b8ef77e)), closes [#290](https://github.com/calops/bkpr/issues/290)
* **usage:** fold unattributed Omp OpenCode Go allowances ([#298](https://github.com/calops/bkpr/issues/298)) ([568e67e](https://github.com/calops/bkpr/commit/568e67eea88c416db5976e07fc1a42bb4060b28b))

## [0.18.0](https://github.com/calops/bkpr/compare/v0.17.0...v0.18.0) (2026-12-17)

### Features

* **chat:** improve inline images and mobile attachments ([#283](https://github.com/calops/bkpr/issues/283)) ([2286389](https://github.com/calops/bkpr/commit/22863890ce69175e68fe1214a314b27ec92175fe))
* **chat:** show numbered attachment references ([#276](https://github.com/calops/bkpr/issues/276)) ([7557651](https://github.com/calops/bkpr/commit/7557651ee66b243803f425c24bfa89363053cfe6)), closes [#271](https://github.com/calops/bkpr/issues/271)
* **client:** add pane zoom ([#280](https://github.com/calops/bkpr/issues/280)) ([ce22bcd](https://github.com/calops/bkpr/commit/ce22bcdb2a9ca3c1127664766092e6fd3cdac8b0)), closes [#28](https://github.com/calops/bkpr/issues/28)
* **client:** improve create-dialog working directory field ([#279](https://github.com/calops/bkpr/issues/279)) ([8b56e8c](https://github.com/calops/bkpr/commit/8b56e8c7e13a3b0fa1982d4ff7135e81e911ae46)), closes [#9](https://github.com/calops/bkpr/issues/9)
* **harness:** replace automatic wrappers with bkpr run hint ([#282](https://github.com/calops/bkpr/issues/282)) ([8eb0fb1](https://github.com/calops/bkpr/commit/8eb0fb1ddd036870524fdf84945e19fa140899aa))
* **roles:** restore Coordinator after orderly shutdown ([#273](https://github.com/calops/bkpr/issues/273)) ([892d52e](https://github.com/calops/bkpr/commit/892d52e689283cc1b1231566ed6c24f99c9cebb3))

### Bug Fixes

* **ci:** upgrade workflows to Node 24 action releases ([#268](https://github.com/calops/bkpr/issues/268)) ([2cd2652](https://github.com/calops/bkpr/commit/2cd2652ba86a1b5c6654880080d957087e2b9ead))
* keep the forwarded SSH agent across attachments ([#277](https://github.com/calops/bkpr/issues/277)) ([0c1d06f](https://github.com/calops/bkpr/commit/0c1d06ff513584f9a4d71d739e9b6a48603ef3e2))
* **mobile:** preserve active sessions during channel contention ([#275](https://github.com/calops/bkpr/issues/275)) ([428f8ac](https://github.com/calops/bkpr/commit/428f8ac85c667199aa84b2c147424cbe2cd0adb5)), closes [#272](https://github.com/calops/bkpr/issues/272)

## [0.17.0](https://github.com/calops/bkpr/compare/v0.16.0...v0.17.0) (2026-12-16)

### Features

* **mobile:** improve chat and terminal composer ([#266](https://github.com/calops/bkpr/issues/266)) ([63e2e1a](https://github.com/calops/bkpr/commit/63e2e1ad1b1a305e2d9b95fb7c62d5211b67044f))

## [0.16.0](https://github.com/calops/bkpr/compare/v0.15.0...v0.16.0) (2026-12-15)

### Features

* **channels:** expose exact unread attention counts ([414ef8e](https://github.com/calops/bkpr/commit/414ef8ea02e34cc8379d93cecc3556afaca0fe34)), closes [#175](https://github.com/calops/bkpr/issues/175)
* collect and serve passive harness usage observations ([#216](https://github.com/calops/bkpr/issues/216)) ([dd7dfbe](https://github.com/calops/bkpr/commit/dd7dfbea033a0b1462b6df05b27db2c7cc808b05))
* **harness:** collect passive provider usage limits ([#214](https://github.com/calops/bkpr/issues/214)) ([7aebced](https://github.com/calops/bkpr/commit/7aebced56861c3d6d7d8f85d3f46f286da8d1b03))
* **mobile:** display provider usage limits ([#212](https://github.com/calops/bkpr/issues/212)) ([b0ddd9f](https://github.com/calops/bkpr/commit/b0ddd9f69f1dea94143d588bbd8c80703d83d377)), closes [#211](https://github.com/calops/bkpr/issues/211) [#210](https://github.com/calops/bkpr/issues/210) [v0.14.0/#207](https://github.com/v0.14.0/bkpr/issues/207)
* **tui:** improve workspace channel composer ([#261](https://github.com/calops/bkpr/issues/261)) ([53ecdc6](https://github.com/calops/bkpr/commit/53ecdc6dfc6cb8537a1f8b096d2eff7fc47cc581))
* **tui:** show passive provider usage in the sidebar ([#217](https://github.com/calops/bkpr/issues/217)) ([6a9eff2](https://github.com/calops/bkpr/commit/6a9eff2f4e5678fa66fbd1d8f0ac1db1d0aedc19))
* **usage:** curate quota summaries in the daemon ([#263](https://github.com/calops/bkpr/issues/263)) ([d63e20b](https://github.com/calops/bkpr/commit/d63e20b60930e849c9ca2e577c531b6207baa22b))

### Bug Fixes

* bound channel admission waits and share receiver Busy retry ([#259](https://github.com/calops/bkpr/issues/259)) ([3061d7c](https://github.com/calops/bkpr/commit/3061d7ccd40e19ccde58ec6c16c79edacf8c2322)), closes [#224](https://github.com/calops/bkpr/issues/224)
* **mobile:** show session startup refusals without retiring the remote ([8dba74a](https://github.com/calops/bkpr/commit/8dba74a570b573ccf3d238f0de809b0c6e773315)), closes [#196](https://github.com/calops/bkpr/issues/196)
* **sandbox:** keep runtime socket paths short for long names ([4b606cc](https://github.com/calops/bkpr/commit/4b606ccee6c406e13c184ef6b770bac7d1a378b2)), closes [#90](https://github.com/calops/bkpr/issues/90)
* **test:** compare pane context membership without a frozen registry ([33853f3](https://github.com/calops/bkpr/commit/33853f3a877f27c77f9a2f204a0a7f0a5319f3d8)), closes [#138](https://github.com/calops/bkpr/issues/138)
* **test:** wait for the state-root lease before reopening it ([e2fc81e](https://github.com/calops/bkpr/commit/e2fc81ee37ab6cabc93554f3d874fa96c858aaee)), closes [#127](https://github.com/calops/bkpr/issues/127)
* **tui:** compact repeated anonymous usage reports ([#237](https://github.com/calops/bkpr/issues/237)) ([c29b906](https://github.com/calops/bkpr/commit/c29b906150e40bc92a6e8dccf1956b50ac02988f))
* **tui:** keep inferred colours distinct across palettes ([#250](https://github.com/calops/bkpr/issues/250)) ([f1e8781](https://github.com/calops/bkpr/commit/f1e8781c5ca429dde2129f999705d115f91423bd))
* **tui:** keep usage rows stable across focus changes ([#243](https://github.com/calops/bkpr/issues/243)) ([c2a6631](https://github.com/calops/bkpr/commit/c2a6631e25ce5df492bf854dac18df0df872166d))
* **tui:** merge paired keybind hints and share paging display ([bf8db11](https://github.com/calops/bkpr/commit/bf8db11b33c6662408d61d6d479417de4aaca724))
* **tui:** reserve room for status icons beside the scrollbar ([#235](https://github.com/calops/bkpr/issues/235)) ([85df9c7](https://github.com/calops/bkpr/commit/85df9c74ffb9b9bf87b3bcd1d6fd5746a93a8394))
* **tui:** start new panes in the focused foreground directory ([a3fb8b4](https://github.com/calops/bkpr/commit/a3fb8b46e93295cbe8a165e60db364cf631d9dbc)), closes [#29](https://github.com/calops/bkpr/issues/29)
* **usage:** attribute Claude allowances to local profiles ([#252](https://github.com/calops/bkpr/issues/252)) ([4c648d5](https://github.com/calops/bkpr/commit/4c648d58f38f8026e75b4e7342d8fcd418e49b4a))
* **usage:** keep OpenCode member quotas source-local ([#256](https://github.com/calops/bkpr/issues/256)) ([3eb34c9](https://github.com/calops/bkpr/commit/3eb34c969b7efc680493b8eac520231e4f8ebbb5))
* **usage:** withdraw reports when their launch ends ([#260](https://github.com/calops/bkpr/issues/260)) ([bd7509b](https://github.com/calops/bkpr/commit/bd7509b27e9d586d9356476764e0030f5913971b))

## [0.15.0](https://github.com/calops/bkpr/compare/v0.14.0...v0.15.0) (2026-12-11)

### Features

* **tui:** render readable Markdown in workspace channels ([#220](https://github.com/calops/bkpr/issues/220)) ([c439c5d](https://github.com/calops/bkpr/commit/c439c5d2b175d5a0cf5ee812dfc5a97aab48e8b3)), closes [#219](https://github.com/calops/bkpr/issues/219)

## [0.14.0](https://github.com/calops/bkpr/compare/v0.13.1...v0.14.0) (2026-12-10)

### ⚠ BREAKING CHANGES

* **mobile:** Android now installs as dev.bkpr rather than dev.bkpr.foreground. This is a new installation: authorize its SSH key and pair notifications again. Package-local settings and AndroidKeyStore credentials do not transfer.

### Features

* **channels:** acknowledge requests with replies and wake reply authors ([8bcaec1](https://github.com/calops/bkpr/commit/8bcaec1027af75f1a4b8aa990e5ea25a44a588f4))

### Bug Fixes

* **mobile:** handle backend confirmations and correct Android identity ([#206](https://github.com/calops/bkpr/issues/206)) ([66af8c6](https://github.com/calops/bkpr/commit/66af8c6f8bbc6b9cbc241e399864468a67b09ac7)), closes [#205](https://github.com/calops/bkpr/issues/205)
* **mobile:** improve terminal sizing and channel navigation ([#207](https://github.com/calops/bkpr/issues/207)) ([6841a64](https://github.com/calops/bkpr/commit/6841a64667af4f66cb0dbaf72ba0da0936666ce5))
* **release:** version downloadable asset filenames ([#204](https://github.com/calops/bkpr/issues/204)) ([e065ed2](https://github.com/calops/bkpr/commit/e065ed2a3d5a23ed4daec726e67a48785f03ec15)), closes [#203](https://github.com/calops/bkpr/issues/203)

## [0.13.1](https://github.com/calops/bkpr/compare/v0.13.0...v0.13.1) (2026-12-09)

### Bug Fixes

* **mobile:** harden Android builds and pairing feedback ([#198](https://github.com/calops/bkpr/issues/198)) ([ce5ab02](https://github.com/calops/bkpr/commit/ce5ab026c007001936c6c9a0e8e3f84be4233aad))

## Unreleased

### Features

- Improve the workspace channel composer: add icon Attach and Send buttons with right margin and responsive side-by-side/stacked layouts, widen the first-line chevron, and grow the input up to ten scrollable rows with a scrollbar. Ctrl-w now deletes the previous line's word from a line start.
- Improve the mobile chat and terminal composer: wrap and grow up to a scrollable maximum height with caret visibility, expose shared Attach and Send actions that stack when tall, and upload picked Android documents into writable channel posts.
- Show passive provider usage limits above the sidebar key hints through one shared fancy/plain popup, bounded to the sidebar. Preserve provider icons, conditional account labels, every reported window and complete native scope notes/restriction state. Use relative reset countdowns, one honest account age and caller-configurable 50/80%-used semantic bar colors. Keep unrelated/stale rates muted and support keyboard/mouse scrolling (#210).
- Warn once per live harness launch when native usage reports a version/API requirement, retaining read-only Details and explicit unknown versions without changing installed programs or settings (#210).

### Bug Fixes

- Prefer newer native quota observations over older live publishers; keep selected retired data stale and muted.
- Keep fresh quota severity colors without a native relevance filter; provider-only selections mute other providers without inventing account association.
- Compact sidebar quotas to one normalized icon/amount/time row per native window, with complete facts behind shared summary/details disclosure. Keep banked-reset inventory and next expiry distinct from refill. Use untitled full-width cards with a one-row gap, aligned amount/track columns, subdued unfilled tracks and the source provider icon on Resets rows (#210).
- Preserve independent quota sample ages across sparse bucket updates and transient usage-subscription capacity refusals. Keep account-logo hues stable without quadratic reconciliation, cache unchanged card effects, and clip narrow metrics inside their frame.

- Include the release tag in downloadable APK and macOS package filenames so different versions can coexist.
- Publish optimized, non-debuggable Android APKs with the existing signing identity and lowercase `bkpr` launcher label.
- Stop notification pairing spinners on permanent provider rejection, unavailable status or expiry, retaining pending devices for explicit revocation.
- Retry temporary HTTP 507 rejections while the UnifiedPush subscriber becomes ready.
- Reject expired notification registration intents before enrollment, including after foreground resume.
- Show the latest revocation outcome instead of an earlier pairing failure.

## [0.13.0](https://github.com/calops/bkpr/compare/v0.12.0...v0.13.0) (2026-12-09)

### ⚠ BREAKING CHANGES

* **tui:** the native wire family is now 12. Upgrade bkpr and bkprd together on local and SSH hosts. Explicitly stop a running incompatible daemon before replacing the pair. BKPA administration and SSH envelope versions are unchanged.

* fix(graphics): confirm resize support before opening observers

TigerVNC closes a new observer if RandR runs before it has processed `DesktopSize`. Confirm support with a private RFB fence before releasing the pane-local resize guard. The remote viewer never gets the fence or holds up RandR.
Verified in Kitty over OpenSSH with 28 ms one-way delay: divider growth and reversal, terminal resize bursts, full frames, and exactly one click after each settled geometry.

* feat(graphics): launch apps from the terminal pane

`bkpr launch` runs literal argv on the owning host from a verified foreground job. The default temporarily replaces the shell only when its writable view has confirmed Kitty support. Split and window launches keep the shell visible.
Restore the same terminal in the graphical leaf’s current slot on close. Removing the leaf or showing the shell separately cancels restoration. Only the initiating attachment gets a selection hint.
Verified all placements locally and over OpenSSH in private Kitty terminals, including shell exit, window teardown, and a second observer. A private xterm refuses replacement without launching or editing the layout.

* test(graphics): migrate viewport regressions to gated observation

* fix(tui): preserve pane activation order across admissions

Late terminal and graphical baselines no longer displace a newer client. A PTY press claims focus before the application sees it.

Revoke launch focus when view policy changes, and keep late graphical selection hints out of keyboard-owned surfaces.

* fix(mobile): keep passive views outside Kitty focus admission

### Features

* **agents:** expose managed display capture and input ([#167](https://github.com/calops/bkpr/issues/167)) ([3bf3354](https://github.com/calops/bkpr/commit/3bf33547983893e92efa0dff29a08e1fdf6c1145))
* **channels:** address unmentioned posts to the coordinator ([196235a](https://github.com/calops/bkpr/commit/196235a715e64bb70235371d270a5b8116b5f09d)), closes [#desk](https://github.com/calops/bkpr/issues/desk)
* **channels:** route desk posts to the coordinator by default ([#146](https://github.com/calops/bkpr/issues/146)) ([0e344f1](https://github.com/calops/bkpr/commit/0e344f17a8b37ce120ef5fb1a44420505c634796)), closes [#desk](https://github.com/calops/bkpr/issues/desk)
* **core:** own external graphical panes ([#162](https://github.com/calops/bkpr/issues/162)) ([7464d7a](https://github.com/calops/bkpr/commit/7464d7a8ec0cbab48ea980202e9c889baafdceec)), closes [#153](https://github.com/calops/bkpr/issues/153)
* **graphical:** authorize local and SSH display access ([#164](https://github.com/calops/bkpr/issues/164)) ([67f8bb1](https://github.com/calops/bkpr/commit/67f8bb114d71236efa017179c209e45e946bcf8b)), closes [#155](https://github.com/calops/bkpr/issues/155)
* **graphical:** launch managed Xvnc application panes ([#163](https://github.com/calops/bkpr/issues/163)) ([3ffc68d](https://github.com/calops/bkpr/commit/3ffc68d66c5a02d0dac6a7cb03acaa3b385c518f)), closes [#154](https://github.com/calops/bkpr/issues/154)
* **graphical:** size managed panes to native content pixels ([#171](https://github.com/calops/bkpr/issues/171)) ([fe2fdc2](https://github.com/calops/bkpr/commit/fe2fdc2b65801a7a9ab8854130bfc53b892fffde)), closes [#170](https://github.com/calops/bkpr/issues/170)
* **install:** update all recorded integration profiles ([#143](https://github.com/calops/bkpr/issues/143)) ([79ee9ca](https://github.com/calops/bkpr/commit/79ee9cac981c091b7a4267b08551f9a9a3657988))
* **mobile:** add an interactive Slint design preview ([#140](https://github.com/calops/bkpr/issues/140)) ([bcb7b73](https://github.com/calops/bkpr/commit/bcb7b738312cf1e4351a4c7954fc187f28aab3a4))
* **mobile:** render and browse workspace channels ([#190](https://github.com/calops/bkpr/issues/190)) ([cf4570f](https://github.com/calops/bkpr/commit/cf4570fb5421db4dc2811682bae70c5007b44d8a))
* **remote:** create or recover sessions on first SSH attachment ([#137](https://github.com/calops/bkpr/issues/137)) ([0d6541d](https://github.com/calops/bkpr/commit/0d6541d6f17a06eb9a5e69597a2dd5d215b3409a))
* **rfb:** decode bounded headless framebuffer updates ([#161](https://github.com/calops/bkpr/issues/161)) ([dc4b131](https://github.com/calops/bkpr/commit/dc4b1314bcb94c07bd8fe1b3c7757b5046ee7bdd)), closes [#152](https://github.com/calops/bkpr/issues/152) [#155](https://github.com/calops/bkpr/issues/155)
* **rfb:** prefer lossless Tight for graphical panes ([#178](https://github.com/calops/bkpr/issues/178)) ([9c28c85](https://github.com/calops/bkpr/commit/9c28c85126c4db240dc1a21d5ebbf8631a3fee00))
* **tui:** acquire graphical control on deliberate focus ([#169](https://github.com/calops/bkpr/issues/169)) ([d617d88](https://github.com/calops/bkpr/commit/d617d88883f15c717004b1b784e3200354baf403))
* **tui:** make graphical panes interactive ([#166](https://github.com/calops/bkpr/issues/166)) ([4c748d0](https://github.com/calops/bkpr/commit/4c748d0ec3469f83108560422e39dcdfe8646648)), closes [#157](https://github.com/calops/bkpr/issues/157)
* **tui:** present local and remote graphical panes ([#165](https://github.com/calops/bkpr/issues/165)) ([7bc5a28](https://github.com/calops/bkpr/commit/7bc5a28506dcd983aec365976305d4e17b044aef)), closes [#156](https://github.com/calops/bkpr/issues/156)
* **tui:** reclaim pane focus and sizing on deliberate activation ([#173](https://github.com/calops/bkpr/issues/173)) ([4bfabe1](https://github.com/calops/bkpr/commit/4bfabe15c8c8c9c1a7af2fa619a31c2022b08092))
* **tui:** soften plain borders and let popup fills define their edges ([e679a93](https://github.com/calops/bkpr/commit/e679a93ac0752f5aec189960d62fdadbce6ec3db))

### Bug Fixes

* **channels:** broadcast only when the coordinator role is vacant ([1127118](https://github.com/calops/bkpr/commit/11271180be5dae9d1a26c8f19e3dc774228b39c7))
* **channels:** retain the coordinator name shown on addressed posts ([439c3df](https://github.com/calops/bkpr/commit/439c3df589b82ea03552cad06c718c67a9b22578))
* **omp:** keep managed tools and wakes launch-local ([#141](https://github.com/calops/bkpr/issues/141)) ([fc41330](https://github.com/calops/bkpr/commit/fc4133046726fa616a767aa66182b6c43430d958))
* **release:** publish from merged version pull requests ([#194](https://github.com/calops/bkpr/issues/194)) ([7238eeb](https://github.com/calops/bkpr/commit/7238eeb8a1a9377e43042b1fcb57bc6e20295f0e))
* **showcase:** display the Codex hover card in the final frame ([3001a45](https://github.com/calops/bkpr/commit/3001a459406976d0514579d2d82e867785daff00))
* **showcase:** restore README capture for the published release ([#150](https://github.com/calops/bkpr/issues/150)) ([542b7e2](https://github.com/calops/bkpr/commit/542b7e2f445331545ba588162fe363c6ed659053))
* **showcase:** select visible pane titles and clear the sidebar hover ([04062df](https://github.com/calops/bkpr/commit/04062df3b6f02ab2771af173acd0c952b0194a21))
* **showcase:** verify the release tag and hovered launch ([36077bd](https://github.com/calops/bkpr/commit/36077bdc617168702568b0c86fdda509362f8ec0))
* **ssh:** explain native protocol mismatches ([#177](https://github.com/calops/bkpr/issues/177)) ([266d17e](https://github.com/calops/bkpr/commit/266d17eef97a739a7d149a277811b47116652670)), closes [#176](https://github.com/calops/bkpr/issues/176)
* **tui:** darken the pane finder in both chrome modes ([e1fb8e9](https://github.com/calops/bkpr/commit/e1fb8e951a3289ffd37716e06a0e44379c006848))
* **tui:** draw key hints beneath other overlays ([5a0b4f9](https://github.com/calops/bkpr/commit/5a0b4f9f20319c74c8e512eb015d367cdb690dde))
* **tui:** keep plain popup edges visible against pane content ([7175008](https://github.com/calops/bkpr/commit/7175008850dd544d222a9ad4322208c5694ca13d))
* **tui:** restore the displayed window after remote reconnect ([#192](https://github.com/calops/bkpr/issues/192)) ([f297494](https://github.com/calops/bkpr/commit/f297494e0ee22ac69c6440ede69965d0f35ea534))
* **tui:** send graphical wheel notches in one round trip ([#183](https://github.com/calops/bkpr/issues/183)) ([dd9bd23](https://github.com/calops/bkpr/commit/dd9bd23d890b9ff7e59bc3fee9055c9a57a5ea60))

### Performance Improvements

* **rfb:** overlap managed framebuffer requests ([#181](https://github.com/calops/bkpr/issues/181)) ([f121ddd](https://github.com/calops/bkpr/commit/f121ddd492d67cac583503fb734107264460d615))
* **tui:** adapt uploads to shallow graphical damage ([#179](https://github.com/calops/bkpr/issues/179)) ([108a954](https://github.com/calops/bkpr/commit/108a954361fa950e7a0ac41f972d028110a44b8b))

## Unreleased

### Breaking changes

* **protocol:** native family 12 separates view policy updates from deliberate pane activation. Use matching `bkpr` and `bkprd` binaries on local and SSH hosts. Existing daemons aren't restarted on a mismatch; use the explicit `bkpr daemon stop` before replacing a running daemon.

### Features

* **mobile:** render channel messages as Markdown without collapsing paragraph breaks. Wide tables scroll horizontally instead of wrapping their cells. Show message tags and attachment cards, with PNG previews and verified file saves on Android.
* **mobile:** show local timestamps beside channel message authors.
* **mobile:** load workspace summaries for attached sessions in the background. Keep recently opened channels in quick access and show the chat status pill only for loading, unavailable or read-only views.
* **mobile:** save attachments directly to Downloads or a custom folder set in Settings, without leaving the conversation.
* **rfb:** add a headless, lossless RFB client with bounded framebuffer updates, typed input, and a stream handoff that requires the configured security type. This does not yet expose graphical panes ([#152](https://github.com/calops/bkpr/issues/152)).
* **panes:** register an external graphical pane in a window through `bkpr request`. Registration survives client detach and shell exit, not a daemon restart. Closing the pane leaves the external display running ([#153](https://github.com/calops/bkpr/issues/153)).
* **panes:** launch and supervise private Xvnc apps on Linux with the optional `bkpr-xvnc-host` package ([#154](https://github.com/calops/bkpr/issues/154)).
* **tui:** show graphical panes from local and SSH sessions in Kitty. Terminals without Kitty graphics show why the pane can't be displayed ([#156](https://github.com/calops/bkpr/issues/156)).
* **tui:** attach, launch, and close graphical panes from the terminal UI. Managed displays accept keyboard and pointer input from one controller at a time; users can grant control to a live agent or take it back ([#157](https://github.com/calops/bkpr/issues/157)).
* **tui:** accept a shell command line for managed graphical apps and run it using the owning session's shell, including over SSH. Confirmation dialogs share keyboard and mouse buttons that default to the non-affirmative choice.
* **agents:** discover graphical panes, launch managed Xvnc apps, capture PNG screenshots without a TUI, and send typed input with an exact controller grant ([#158](https://github.com/calops/bkpr/issues/158)).
* **tui:** give managed graphical pane control to the last writable client that deliberately focuses or interacts with it, without a confirmation dialog ([#168](https://github.com/calops/bkpr/issues/168)).
* **tui:** size managed graphical panes to the foreground Kitty view's content pixels locally and over SSH. Other views fit locally, and detached displays keep the last size ([#170](https://github.com/calops/bkpr/issues/170)).
* **tui:** claim PTY and managed graphical pane sizing on deliberate attach, show or interaction. Already-focused Kitty windows no longer need to lose and regain focus before sizing. Passive viewers and repaint don't claim ownership ([#172](https://github.com/calops/bkpr/issues/172)).
* **rfb:** prefer lossless Tight for graphical panes and screenshots. Sources that don't support it can still use ZRLE or Raw.
* **tui:** use smaller lossless uploads for wide, shallow damage in eligible native-size graphical panes. Other updates still use tiles.
* **tui:** overlap one lossless framebuffer request on managed graphical panes. Source resize opens a fresh observation without restarting the display.
* **channels:** new `#desk` channels use **Coordinator first** for user posts. Explicit agent mentions take precedence. An unaddressed post broadcasts only if the role is vacant, not when its holder is temporarily unavailable. Existing ordinary channels can opt in through Settings.
* **install:** `bkpr install --update` updates all recorded Bkpr-owned harness profiles without installing new integrations ([#142](https://github.com/calops/bkpr/issues/142)).
* **tui:** soften plain borders. Sidebar details keep their outline when the pane behind them matches their fill, and picker sections keep a divider when their fills match ([#147](https://github.com/calops/bkpr/issues/147)).
* **tui:** darken the pane finder's results and details in both plain and fancy mode. On near-black backgrounds the finder uses a slightly lighter shade instead.

### Bug Fixes

* **mobile:** keep the current view when switching apps. Chat resyncs in place; terminal input stays paused until explicitly resumed.
* **tui:** preserve activation order when pane views finish opening late, deliver a reclaiming terminal click after its focus report, and keep late graphical launch hints from taking over keyboard-owned surfaces.
* **tui:** recover graphical panes after resize when the daemon is still freeing the old viewer slot.
* **ssh:** explain native protocol mismatches before session lookup or takeover, and show how to select matching builds. A legacy SSH diagnostic never clears an unknown startup outcome ([#176](https://github.com/calops/bkpr/issues/176)).
* **tui:** send each graphical scroll notch in one round trip instead of waiting separately for its press and release. Older daemons keep the two-request path.

* **omp:** restore managed Bkpr tools and wakes without disabling Omp's shared MCP servers. Run `bkpr install omp --update` for each previously installed profile, using its original profile or directory override ([#118](https://github.com/calops/bkpr/issues/118), [#119](https://github.com/calops/bkpr/issues/119)).
* **tui:** return to the last displayed remote window after reconnecting ([#191](https://github.com/calops/bkpr/issues/191)).
* **rfb:** accept legacy desktop resize messages with unused coordinates, reject invalid RFB greetings before negotiation, and include the decoder's license notices in packaged builds.
* **graphical:** bound display handshake waits and isolate slow input startup to its own source. A busy managed input connection no longer discards control; loss after possible input requires recreating the display.
* **tui:** render remote cursors in graphical panes and show a pane-local notice instead of exiting when live views exhaust the scene's graphics budget.
* **graphical:** warn before opening an external viewer, allow attach and close without shell defaults, and release held input when the submitted view becomes invalid.
* **tui:** preserve held modifiers on the first input to a managed graphical pane, release displaced gestures, and discard pending focus requests that are no longer eligible.
* **agents:** keep graphical screenshots read-only when managed input is unavailable, preserve server-painted pointers, and discard late images when a harness conversation changes.

## [0.12.0](https://github.com/calops/bkpr/compare/v0.11.0...v0.12.0) (2026-12-01)

### ⚠ BREAKING CHANGES

* **channels:** use channel_post, channel_wake, channel_read and channel_ack instead of the legacy send, inbox and outbox tools.
* **channels:** Replace legacy agent inbox, outbox and send tools with channel_post, channel_read, channel_read_wake and channel_ack. Upgrade bkpr and bkprd together.

### Features

* **attachments:** compact posted cards and verify JPEG and Markdown ([ed19cef](https://github.com/calops/bkpr/commit/ed19cef04c24d797b143966e1c27a9ecf69b27ae))
* **attachments:** open any verified file with the client desktop ([3eb7f78](https://github.com/calops/bkpr/commit/3eb7f7889cae1be741d53e180da875f5be2df02e))
* **attachments:** wrap file tiles and open source as inert text ([11a06b0](https://github.com/calops/bkpr/commit/11a06b0dcebc8ed8f6a98d1d0281f350c9c67e97))
* **channels:** add a resumable session catalog ([0c6e150](https://github.com/calops/bkpr/commit/0c6e150a574796f128d1817fcf32a52fd7b3eb74)), closes [#79](https://github.com/calops/bkpr/issues/79)
* **channels:** add durable workspace channel engine ([2c424cb](https://github.com/calops/bkpr/commit/2c424cb5a63983daca2f57fe8a391ec121ab24d6))
* **channels:** add durable workspace channels ([#78](https://github.com/calops/bkpr/issues/78)) ([7b326b7](https://github.com/calops/bkpr/commit/7b326b7f5b5c2652aee230d8ec8623c6e74c65da))
* **channels:** deliver native wakes and expose shared MCP ([7bf0189](https://github.com/calops/bkpr/commit/7bf0189fd93445724710d2d9f3a4fbac9d02d956)), closes [#75](https://github.com/calops/bkpr/issues/75)
* **channels:** deliver native wakes and expose shared MCP tools ([#84](https://github.com/calops/bkpr/issues/84)) ([0ad9f5e](https://github.com/calops/bkpr/commit/0ad9f5e7d1ba0d02038bb3cb50d522ae2880fb00))
* **channels:** expand typed sources in native wakes ([387e7de](https://github.com/calops/bkpr/commit/387e7dec0d6e19a7cc7785ec1d5ee0f4636301d8))
* **channels:** expose the selected author’s live mention handle ([10cbd5b](https://github.com/calops/bkpr/commit/10cbd5b6c71f80a6ae116b78927380f2e81cc850))
* **channels:** expose unread state and route attention through host notifications ([#86](https://github.com/calops/bkpr/issues/86)) ([9599cc0](https://github.com/calops/bkpr/commit/9599cc0bb4894b85e2a24bfa5a4cea22ba13490f))
* **channels:** generate bounded thumbnails without downloading originals ([7596fbe](https://github.com/calops/bkpr/commit/7596fbe67ea41b1fa6dea89a20fe6d4332611f41))
* **channels:** include attachment descriptors in expanded agent wakes ([1ab5aca](https://github.com/calops/bkpr/commit/1ab5aca5b81a25018d5f1ce062af7d10f85e0ece))
* **channels:** invite exact live members without replacing the roster ([94bd3f1](https://github.com/calops/bkpr/commit/94bd3f14bc986fc13517ea429f6db95f98229dfe))
* **channels:** move direct messages into private threads ([#85](https://github.com/calops/bkpr/issues/85)) ([b18d25e](https://github.com/calops/bkpr/commit/b18d25ebc8780120f00e7fd8d040da2e0f2cab32))
* **channels:** provision workspace channels and recover membership ([#81](https://github.com/calops/bkpr/issues/81)) ([46ace7d](https://github.com/calops/bkpr/commit/46ace7d7bc71f762c9d55b03d78ffbaf66b49d98))
* **channels:** provision workspace presets and recover memberships ([8d42538](https://github.com/calops/bkpr/commit/8d42538f900e2fb623e6afe0b370b7e14efa4f00))
* **channels:** retain immutable session-owned file attachments ([df497b4](https://github.com/calops/bkpr/commit/df497b4f65cab3e778e10260744be8294ae67a24))
* **channels:** route attention through host notifications ([c2e7571](https://github.com/calops/bkpr/commit/c2e75716b741cc135fb3d4aca79a208720458a43))
* **channels:** stream file attachments over leased local and SSH endpoints ([2af32f1](https://github.com/calops/bkpr/commit/2af32f16dc18e22cdef4a6dd809d138d81ad2ec8))
* **channels:** transfer PNG attachments for managed agents ([049955e](https://github.com/calops/bkpr/commit/049955e3aa787b5407ab8d5bda91c63611378044))
* **channels:** unify direct messages with channel posts ([dd81baa](https://github.com/calops/bkpr/commit/dd81baa15b5b6e89473de116894e961fa8317701))
* **chat:** present action tiles and host-qualified attachment details ([2345c04](https://github.com/calops/bkpr/commit/2345c04e583b12b8e41dd27bcd778f10ecea880c))
* **chat:** save to the client Downloads folder by default ([ffc1e90](https://github.com/calops/bkpr/commit/ffc1e901f55e1dec6b3a340e641416db42e8573a))
* **chat:** stage local files and rich terminal paste in channel drafts ([832a2d0](https://github.com/calops/bkpr/commit/832a2d0cfdffdb5d5c2e2f5e8f13995f9022235e))
* **client:** dispatch verified attachments to the client desktop ([39241a3](https://github.com/calops/bkpr/commit/39241a344a775a3a24ed9ba09762cf36e9f4b5ac))
* **harness:** attach session files from the calling MCP process ([9cca540](https://github.com/calops/bkpr/commit/9cca5401dd24f338e2fe2d498fbc7bdcc0321c5b))
* **protocol:** define workspace role authority on the native wire ([169628c](https://github.com/calops/bkpr/commit/169628caaf3c9817c5a29ee18f696ea747e79ce8))
* **protocol:** stream checked attachment chunks on admitted connections ([cf76ae6](https://github.com/calops/bkpr/commit/cf76ae610ba6add5c201037c64d8abfaaf9ac86c))
* **roles:** fence coordinator aliases by tenure at post commit ([f5e2ad7](https://github.com/calops/bkpr/commit/f5e2ad7e271fc00d6169c0577d99b740f2ed5bee))
* **roles:** grant workspace Coordinator authority by exact launch ([2bf7d84](https://github.com/calops/bkpr/commit/2bf7d84fd682d91fa9006dbbe107aea68ca4bbc5))
* **tui:** add reusable buttons ([4057f94](https://github.com/calops/bkpr/commit/4057f9480ffb8eff639fc7459c7303f2821920e9)), closes [#91](https://github.com/calops/bkpr/issues/91)
* **tui:** add rounded file tiles with shared action buttons ([46779cb](https://github.com/calops/bkpr/commit/46779cb92c801a0c70653238df321402a1044b52))
* **tui:** add workspace channel chat ([#87](https://github.com/calops/bkpr/issues/87)) ([f141a65](https://github.com/calops/bkpr/commit/f141a659cbe8b7301d106a8c4d6c933cbf00b946))
* **tui:** ask explicit role approval questions ([900312a](https://github.com/calops/bkpr/commit/900312a411ae1383a7438df5bc2c433fa1cac976))
* **tui:** color attachment icons by file type ([bf6e284](https://github.com/calops/bkpr/commit/bf6e284a2bf44980e15d395693ec0bdced73eebc))
* **tui:** complete role commands in the chat composer ([d585f08](https://github.com/calops/bkpr/commit/d585f08c7570988c4f29d798eae3c02f4de878d1))
* **tui:** complete tenure-fenced Coordinator mentions ([00c801f](https://github.com/calops/bkpr/commit/00c801f336c5ab34d17000d157475d499a564cb5))
* **tui:** draw sidebar guides for visible panes ([67e76ea](https://github.com/calops/bkpr/commit/67e76eaff20e4c107db825ed231eaf7ce98d4e83))
* **tui:** follow channel attention and open message alerts ([1dbfb44](https://github.com/calops/bkpr/commit/1dbfb44203aed5cbe5044a0258bf29e3a39820b7)), closes [#77](https://github.com/calops/bkpr/issues/77)
* **tui:** invite live agents to explicit channels ([f35f640](https://github.com/calops/bkpr/commit/f35f640c7e0794ce10ed0192fb1b6f6058349f8e))
* **tui:** keep channel members beside chat ([e3ccb50](https://github.com/calops/bkpr/commit/e3ccb50cd645e43ec33ea18554a953995013a5a4))
* **tui:** make each posted file one interactive card ([7daf625](https://github.com/calops/bkpr/commit/7daf6257a4858bbfdb1d87b68c05a356ecfb239e))
* **tui:** open workspace channel conversations ([de70807](https://github.com/calops/bkpr/commit/de70807db33ac69e243612f052e8ad8be98a4736))
* **tui:** render attachment cards from the shared presentation context ([ac69ced](https://github.com/calops/bkpr/commit/ac69ced9571cf68863604f564ad2b58f8ff7b97a))
* **tui:** render authenticated inline channel mentions ([f0d0af3](https://github.com/calops/bkpr/commit/f0d0af31631237cea55a65590d1595c92aab8757))
* **tui:** retain the Coordinator entry across tenures ([fe6736b](https://github.com/calops/bkpr/commit/fe6736be8692f6fb5f5205b83129904df5686de8))
* **tui:** route workspace role commands and consent ([e87d4db](https://github.com/calops/bkpr/commit/e87d4dba1ef328c4d770c676ecc3e56222b38566))
* **tui:** scale file icons to fit the attachment preview ([1b3b920](https://github.com/calops/bkpr/commit/1b3b92077f8ccc3ff9b086f4af0a168c33098818))
* **tui:** show channel members ([eef0fe7](https://github.com/calops/bkpr/commit/eef0fe7b8f338b08d7f9cd36f99e0f5e32ce4e48))
* **tui:** use the Bkpr bee for branding and desktop notifications ([c30923b](https://github.com/calops/bkpr/commit/c30923bf022cceaf58d00d18dfaf30fdec9e2212))

### Bug Fixes

* **agents:** complete idle subscriptions at their deadline ([532ad02](https://github.com/calops/bkpr/commit/532ad02d79eb88a3d23f6461168f3186e5850d45))
* **agents:** show complete managed window creation help ([cc8a4d1](https://github.com/calops/bkpr/commit/cc8a4d1e14ab1d9561f722d3ee404d09b653bcd6))
* **attachments:** release cache locks and keep promised files non-executable ([0cb7cad](https://github.com/calops/bkpr/commit/0cb7cadcc9ac981daaf8bea0cf96103a949dd6a9))
* **branding:** restore the original logo layout ([318bef1](https://github.com/calops/bkpr/commit/318bef18ae65d57ad59df5debc76b483f3fcb6e3))
* **channels:** carry admission checks through native wakes ([df3f8e3](https://github.com/calops/bkpr/commit/df3f8e3e051b69b54ee3d9ad9963d4d6def322c5))
* **channels:** default exact managed collaboration approvals ([b432e14](https://github.com/calops/bkpr/commit/b432e14866ca13b4491f7a9156082b135af09319))
* **channels:** distinguish proposal and desk reply targets ([9647db7](https://github.com/calops/bkpr/commit/9647db76abc6f8682269d86e75ec382b80a82e5b))
* **channels:** enforce user authority and durable history ([50401e9](https://github.com/calops/bkpr/commit/50401e9e4ee63c4bbcf5ddeb9f26cd1f5465d022))
* **channels:** fence bulk transfer authority and file publication ([537be8d](https://github.com/calops/bkpr/commit/537be8d8853e99d4f6b3eb675620f4f3ceb5c198))
* **channels:** fence live membership and retire expired launch work ([cb2d4aa](https://github.com/calops/bkpr/commit/cb2d4aabee431c3d98328d63998bfab820e0659d))
* **channels:** fence native wakes and approval defaults ([ddaf38a](https://github.com/calops/bkpr/commit/ddaf38a85e09f4db1ccc12a2939179b4ec3d33b9))
* **channels:** fence source-linked user posts ([0b3f85a](https://github.com/calops/bkpr/commit/0b3f85a2cf82fe4e48159a4ee32fe4c165a45504))
* **channels:** fence staged files and journal snapshot recovery ([e7bde24](https://github.com/calops/bkpr/commit/e7bde24643f9b3e5317be4ec8a2fd56f9befc40e))
* **channels:** guide agents to coordinate in [#team](https://github.com/calops/bkpr/issues/team) ([fe96941](https://github.com/calops/bkpr/commit/fe96941bc16be64135c329d6c4e11f5cad47b10f))
* **channels:** migrate catalog stores to ordered wakes ([1e3ac05](https://github.com/calops/bkpr/commit/1e3ac059a4ef8f74bc2977507d10d2d31169d0da))
* **channels:** preserve attachment admission and recovery guarantees ([76c45b3](https://github.com/calops/bkpr/commit/76c45b334f1a55ae3d44d9aa5f4e3f6894901b40))
* **channels:** preserve attention handoff across session closure ([f7ceef9](https://github.com/calops/bkpr/commit/f7ceef93497f40cf2df59b1268c1ec392166c4b4))
* **channels:** preserve client authority and bound storage work ([649ee89](https://github.com/calops/bkpr/commit/649ee8902fb3009d0eddd90881cac9f3c0ea5f74))
* **channels:** preserve legacy history and direct wake guarantees ([f495f10](https://github.com/calops/bkpr/commit/f495f10b809174eb91dae739663e65e77e69f674))
* **channels:** preserve transfer authority and protect download destinations ([de6b7ce](https://github.com/calops/bkpr/commit/de6b7ce8e8deef37309700f635e287c093b62f61))
* **channels:** read and reply to a wake without a second lookup ([fc97128](https://github.com/calops/bkpr/commit/fc97128d0188cab1f6b59561248ab0c5df525812))
* **channels:** recheck file authority before publishing a thumbnail ([a125c59](https://github.com/calops/bkpr/commit/a125c59e812261a02d4f3c6eb8d3cfd67be87eda))
* **channels:** reconcile direct and legacy posts with chat labels ([4038300](https://github.com/calops/bkpr/commit/40383002ee1514512a3b23710ff439cff441ce92))
* **channels:** reconcile unified DMs with inline mentions ([0241ea7](https://github.com/calops/bkpr/commit/0241ea74c63202e71c1f55605c987e752e1ad245))
* **channels:** report stale bindings without post-specific wording ([b4fefeb](https://github.com/calops/bkpr/commit/b4fefeb1cd55e1acaf50d4e7039c08578128be51))
* **channels:** resolve ambiguous desk follow-ups with user history ([d812986](https://github.com/calops/bkpr/commit/d81298618d18d063495e246983ebc4a691bf4cec))
* **channels:** retire the duplicate catalog alert path ([d8e26ad](https://github.com/calops/bkpr/commit/d8e26adeb04d600afb7e657c3795292f2055ef18))
* **channels:** reuse routed storage authority for live bulk reads ([33c8472](https://github.com/calops/bkpr/commit/33c8472bd455d9c966766003a4a9419e3b24759c))
* **channels:** target addressed posts in new team channels ([21b66bf](https://github.com/calops/bkpr/commit/21b66bf01546fdc978cfc7a2871cd4e29d584b20)), closes [#team](https://github.com/calops/bkpr/issues/team)
* **channels:** use the bound agent principal for streamed file reads ([7d70c14](https://github.com/calops/bkpr/commit/7d70c1487e146cf6be51eb2f09251cbae7d7a63b))
* **channels:** wait for native wakes during coordination ([c2940a7](https://github.com/calops/bkpr/commit/c2940a751cdd6fb4ccf399a66e2779eff4afe23c))
* **chat:** bind composer attachments to verified input and draft lifetimes ([48ea6ed](https://github.com/calops/bkpr/commit/48ea6ed087e0e11bbbed86e56dd977ac4889c22f))
* **chat:** distinguish local Save from remote Download ([3ddee46](https://github.com/calops/bkpr/commit/3ddee46fdff87eaca68f56ffdf8305fe27827d8f))
* **chat:** keep agent labels independent of terminal titles ([c235598](https://github.com/calops/bkpr/commit/c235598dbdec64bf8cb48b147a33e28a326d9a5b))
* **chat:** keep attachment metadata and actionable errors readable ([d5d0814](https://github.com/calops/bkpr/commit/d5d0814dfa587c8e002db7d8114ff617a5b5f932))
* **chat:** preserve attachment focus, previews and verified Open targets ([8d0548f](https://github.com/calops/bkpr/commit/8d0548f0e1bcf7ce2ae20d0d16927a21a519384a))
* **chat:** show reselection and cancellation at the start of upload feedback ([907d720](https://github.com/calops/bkpr/commit/907d720d47e9c2c4ab753901930df7a791fe557b))
* **composer:** cancel transfer receipt recovery with its send ([4e219d5](https://github.com/calops/bkpr/commit/4e219d5fab6c59e836f277e51d28d253146eb729))
* **core:** retain startup OSC status at the first binding ([5939bfd](https://github.com/calops/bkpr/commit/5939bfdf8ff018052dc0a5ea18eeffe759426a09))
* **dev:** forward bkpr arguments through sandbox ([c76d0d9](https://github.com/calops/bkpr/commit/c76d0d9af4cf14a824233262313ff332c0585255))
* **harness:** cancel stalled file admission before socket handoff ([136f806](https://github.com/calops/bkpr/commit/136f806458a1376c75669dd2044c2cc284a08b08))
* **mcp:** preserve attachment authority and receipts through cancellation ([e219995](https://github.com/calops/bkpr/commit/e21999515d49575ab78a56000c1a668995f7481a))
* **mcp:** propagate attachment lookup cancellation and validate relay admission ([4f5a5d6](https://github.com/calops/bkpr/commit/4f5a5d6541021e5a1db307b7cebc662165e90bcd))
* **protocol:** preserve existing native agent request tags ([7a97357](https://github.com/calops/bkpr/commit/7a973572f27e09cafbf4cdecd962228ef1d3c8a6))
* **roles:** fence withdrawn approvals and release stale wake claims ([af9c5e7](https://github.com/calops/bkpr/commit/af9c5e716380f4383aee9be5488abbb219995002))
* **showcase:** observe session socket removal during teardown ([ea143e5](https://github.com/calops/bkpr/commit/ea143e5d7caade6d90900cb245e696cfa06ddea2))
* **tui:** align channel and member rail padding ([5f8e625](https://github.com/calops/bkpr/commit/5f8e625b57b352e565dc74cac629132e7bfd72d2))
* **tui:** align chat with native pane layout ([5d22cd2](https://github.com/calops/bkpr/commit/5d22cd2a6bdc1aa39ad120f11a0b2e6b665b4775))
* **tui:** anchor Coordinator assignment to its dropdown ([c3ca158](https://github.com/calops/bkpr/commit/c3ca158cbda9c77a8900f07d512cf8b98736ecaa))
* **tui:** blend chat recesses into their actual surfaces ([5c696a4](https://github.com/calops/bkpr/commit/5c696a4d233ea6ce9e1beb45b796ebabf49e1ddd))
* **tui:** consume channel alerts from the notification feed ([ed9cdc6](https://github.com/calops/bkpr/commit/ed9cdc6026a380ac6742e0e4f4d7563dd2be4649))
* **tui:** distinguish archived role tenures ([313b59a](https://github.com/calops/bkpr/commit/313b59a958544ffb78ceac29e9edf08b8f203712))
* **tui:** fence role decisions and assignment gestures ([9e9ee61](https://github.com/calops/bkpr/commit/9e9ee616ee08c0a3c7c31916bfe8a9d172fe2ba6))
* **tui:** fence role replies across attachment focus changes ([f707f63](https://github.com/calops/bkpr/commit/f707f63847af69ca7d873ca6bee7bb1edca1f270))
* **tui:** finish channel form and list styling ([f3bd2d0](https://github.com/calops/bkpr/commit/f3bd2d0fbf9cb80285b295df8482e58e36ed5fb1))
* **tui:** fit attachment cards to their three content rows ([839ace2](https://github.com/calops/bkpr/commit/839ace26c038f2f19b643391e472dd7984927818))
* **tui:** flatten single-pane windows in the sidebar ([4a1ba6f](https://github.com/calops/bkpr/commit/4a1ba6f465a4b8e9b652ca71915b07853634f9cd))
* **tui:** harden workspace role controls and consent ([66f36a4](https://github.com/calops/bkpr/commit/66f36a45fbbeb94fd0ec8952be2d4c4649d0e03f))
* **tui:** inset chat controls and add action icons ([5540914](https://github.com/calops/bkpr/commit/5540914e1734b460058d31859b35669ba178944e))
* **tui:** join chat recesses inside the workspace pane ([5134e6a](https://github.com/calops/bkpr/commit/5134e6a6ce09059c12120a8b254288de31efcfa8))
* **tui:** join plain pane borders ([a527328](https://github.com/calops/bkpr/commit/a5273282aff0937627987fd7c57d047488253199)), closes [#70](https://github.com/calops/bkpr/issues/70)
* **tui:** keep channel chat steady and editable ([74cff66](https://github.com/calops/bkpr/commit/74cff6666c3931eb3cbad4ed206b5d56da48c25d))
* **tui:** keep chat highlights visible above recess fills ([ef731cb](https://github.com/calops/bkpr/commit/ef731cb1f8b9d20d1fc0dd3583ba41c55ead8945))
* **tui:** keep keyboard focus in the chat composer ([2681e1b](https://github.com/calops/bkpr/commit/2681e1b27ed31c2add32963e8b59a39d41959bde))
* **tui:** keep sidebar hover popup open on click ([5a948d2](https://github.com/calops/bkpr/commit/5a948d2abb03a1bd809bb0f14e1bca1584fc63ed))
* **tui:** open chat PNGs in the native image viewer ([2c2a175](https://github.com/calops/bkpr/commit/2c2a17558555f0d27aac159f28a0427abecb2eaf))
* **tui:** preserve blank lines between chat Markdown blocks ([b7055b2](https://github.com/calops/bkpr/commit/b7055b2b053d393d1915b55f9cf8a3bfb0c34a82))
* **tui:** preserve chat divider pointer capture ([4ec5713](https://github.com/calops/bkpr/commit/4ec57137f0263d17458d3378922c9c2f28461fdb))
* **tui:** preserve chat receipts and exact selection ([077a125](https://github.com/calops/bkpr/commit/077a125866b2c9a83aaa37afbecb167411699a25))
* **tui:** recess chat section materials ([9953ed7](https://github.com/calops/bkpr/commit/9953ed72d12bcad868db11ababd822e2d9a3ee2f))
* **tui:** recess fields and fit channel dialogs to content ([12572ef](https://github.com/calops/bkpr/commit/12572ef88485a3d74a97d6317ecfa8b83316d6ef))
* **tui:** reconcile chat rendering with sidebar guides ([b0cf771](https://github.com/calops/bkpr/commit/b0cf771ea3555c91e1391a140276faf78928f1f6))
* **tui:** refine workspace chat layout and pointer feedback ([4e266ce](https://github.com/calops/bkpr/commit/4e266ce932818d80e40db96cb62abbcd0c989bd3))
* **tui:** reserve two cells for copy icons ([551cf8c](https://github.com/calops/bkpr/commit/551cf8ca3699412b05d1610be512f2d2d2b7a006))
* **tui:** restore the rounded chat recesses ([8f3373b](https://github.com/calops/bkpr/commit/8f3373b45153467dbd4a978c9a2ab33f3b24ca89))
* **tui:** restore the thread inlay and sidebar highlight ([4dbbea2](https://github.com/calops/bkpr/commit/4dbbea2dcf0fb2c9c7e3e4b971ff458eca83315d))
* **tui:** retain the combined chrome material set ([70e9711](https://github.com/calops/bkpr/commit/70e97118dc794f6db1c1a8d10db9a52e89576d1c))
* **tui:** round inactive pane corners ([84a9c9b](https://github.com/calops/bkpr/commit/84a9c9bb86a86e2e627c657703eed0cbf66e7c56))
* **tui:** round shared fancy button corners ([0a1b90a](https://github.com/calops/bkpr/commit/0a1b90aab247b313cd0298b553c89d34a6eadf53))
* **tui:** share spacing for wide button icons ([39685f9](https://github.com/calops/bkpr/commit/39685f9fa6a397d977d5ff47107e5b73d8a791a2))
* **tui:** share the chat split seams ([1b329c7](https://github.com/calops/bkpr/commit/1b329c75256b85a552e858e804f3d776740a914b))
* **tui:** show shared resize feedback on chat dividers ([8d8805a](https://github.com/calops/bkpr/commit/8d8805adc80a96d73a57c0b8b13632fa471b17ef))
* **tui:** use shared buttons for chat controls ([b15a5ff](https://github.com/calops/bkpr/commit/b15a5ff3abcfe4060ecd59d7d3e0fff8d916a133))
* **tui:** use shared chrome for Coordinator dropdown ([f83d21b](https://github.com/calops/bkpr/commit/f83d21b08b4b592fb29f21acddb3f5ff041168dc))
* **tui:** use shared dialogs for channel settings and creation ([8d6a70a](https://github.com/calops/bkpr/commit/8d6a70a9f36db3bfa05a9949cef76089e9347ecf))
* **tui:** use the Material copy icon ([5109987](https://github.com/calops/bkpr/commit/510998703163d9ee4669c6cde3f767cbb74813fb))

### Performance Improvements

* **ssh:** give active streams 4 MiB of shared receive headroom ([875610e](https://github.com/calops/bkpr/commit/875610e7f4fbbaea2b1e3d51842ac2a39678d2b7))
* **tui:** defer local drop fingerprint until a capable composer is visible ([695b2dc](https://github.com/calops/bkpr/commit/695b2dc69938fccc65ec770e60ab0584363ee162))

## Unreleased

### ⚠ BREAKING CHANGES

* **channels:** remove the MCP tools `send_message`, `read_inbox`, `read_message`, `ack_message` and `inspect_outbox`. Send, receive and acknowledge direct messages with `channel_post`, `channel_wake`, `channel_read` and `channel_ack` ([#76](https://github.com/calops/bkpr/issues/76)).

### Features

* **channels:** stream generic file attachments over the owning local or SSH session, stop transfers on channel access loss, and protect managed originals during Download ([#121](https://github.com/calops/bkpr/issues/121)).
* **channels:** expose shared agent channel tools and addressed native wakes ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** fetch an addressed or singleton wake's first body page and reply target in one authenticated call ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** link posts to an exact source and include one authorized source page in a wake lookup on request ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** let managed agents upload and fetch PNG attachments without putting image bytes in tool context ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** retain immutable session-owned file snapshots with named, host-qualified attachment descriptors and authorized local resolution ([#120](https://github.com/calops/bkpr/issues/120))
* **channels:** let managed agents attach regular files and use named session-local snapshots without fetching contents through MCP. Cancelling an upload preserves any confirmed receipt; the original launch binding can recover it by key ([#122](https://github.com/calops/bkpr/issues/122)).
* **channels:** include a live author mention in the selected wake post so peers can address their reply without a roster lookup
* **channels:** route private messages through the channel engine and preserve private history after acknowledgement and session restart ([#76](https://github.com/calops/bkpr/issues/76))
* **channels:** expose a resumable session catalog and unread attention for local and SSH attachments ([#79](https://github.com/calops/bkpr/issues/79))
* **channels:** route questions and reports through host notifications without sending chat bodies
* **tui:** open workspace channels with drafts, exact mentions and unread attention without replacing native panes ([#77](https://github.com/calops/bkpr/issues/77))
* **channels:** color exact inline agent mentions in newly authored posts and in the picker using the participant's transcript color.
* **roles:** let managed agents request the workspace Coordinator role, with exact user approval, private tenure threads and live delegation checks ([#109](https://github.com/calops/bkpr/issues/109))
* **channels:** add an exact live agent to an explicit channel without overwriting other members ([#109](https://github.com/calops/bkpr/issues/109))
* **roles:** fence structured `@coordinator` mentions by the selected tenure and live binding ([#109](https://github.com/calops/bkpr/issues/109))
* **tui:** approve Coordinator requests, grant or clear the role from the channel composer, and browse live channel members ([#110](https://github.com/calops/bkpr/issues/110)).
* **tui:** show posted files as compact cards with PNG previews, a solid theme-colored face in plain mode and rounded corners in fancy mode. Files without thumbnails use a filetype icon in the preview slot, up to three rows high on terminals that support text scaling. Known filenames and extensions use contrast-adjusted devicons colors on truecolor terminals. Save local attachments or download them from SSH sessions. Open uses the client desktop; files labeled as Python open in a text editor ([#124](https://github.com/calops/bkpr/issues/124)).

### Bug Fixes

* **roles:** guide managed agents to check and request the workspace role when explicitly assigned, without opening a prompt for one-task leads ([#109](https://github.com/calops/bkpr/issues/109))
* **roles:** keep withdrawn approval prompts stale and let a live Coordinator be mentioned again after switching native conversations ([#109](https://github.com/calops/bkpr/issues/109))
* **channels:** guide agents to verify earlier user context for ambiguous `#desk` follow-ups without replaying completed work ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** keep the user-chosen lead scoped to the current request and route one synthesized report to the original `#desk` post unless the user asks for individual reports ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** default new `#team` channels to waking only mentioned agents when addressed and all eligible peers otherwise, without rewriting saved settings ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** default exact Claude and fresh managed Codex collaboration tools to native allow, and accept workspace selectors in agent channel reads and history ([#75](https://github.com/calops/bkpr/issues/75))
* **control:** show required terminal geometry and a copyable managed Omp launch in `window.create` help
* **channels:** distinguish peer and final `#desk` reply targets, and explain Claude's native Stop-hook wake pointers ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** keep wakes live under channel-store pressure, fence recipient callbacks at admission, and preserve native receipts through membership removal ([#75](https://github.com/calops/bkpr/issues/75))
* **channels:** return canonical reply targets on exact reads and reject source-linked writes on older native peers before dispatch ([#75](https://github.com/calops/bkpr/issues/75))
* **agents:** scope native collaboration approvals to verified managed Claude registrations and fresh, admitted Codex threads
* **tui:** retain recent channel history when switching. Shift-Enter is the only newline shortcut.
* **tui:** copy chat history without leaving the composer, edit drafts with readline shortcuts, and keep author and mention labels independent of transient terminal titles.
* **tui:** preserve Markdown paragraph spacing and blank code lines when displaying and copying chat posts.
* **tui:** keep chat in one pane with recessed sections. Use slightly lighter section interiors, tint the full composer, and match the edge materials to the pane and section fills.
* **tui:** align workspace chat badges with pane status icons and extend selected sidebar highlights cleanly to the pane edge.
* **tui:** center the empty chat, highlight channel rows on hover, and keep typing in the composer after channel or history clicks. Tab opens a separate channel chooser.
* **tui:** Alt-click an inline chat PNG to open the original in the shared pane image viewer.
* **tui:** use inset shared buttons with Nerd Font icons for channel creation and settings, with matching hitboxes in fancy and plain modes.
* **tui:** use standard modal dialogs for channel creation and settings, with shared form controls and composer focus restoration.
* **tui:** round shared fancy button corners without changing their hitboxes or plain presentation.
* **tui:** fit channel dialogs to their content, with recessed fancy text fields and checkboxes, floating dropdowns, and matching hit geometry in plain mode.
* **tui:** center the Channels heading and separate it from the first channel with a blank row.
* **channels:** new `#desk` channels wake only explicitly mentioned agents for agent-authored posts; existing settings are unchanged.
* **tui:** keep the original request when retrying an unconfirmed chat send, keep the selected mention visible, and resolve desktop alerts against the owning session even while its catalog catches up.

## [0.11.0](https://github.com/calops/bkpr/compare/v0.10.0...v0.11.0) (2026-11-23)

### Features

* **tui:** add horizontal padding inside fancy panes ([4fd97f9](https://github.com/calops/bkpr/commit/4fd97f9415502412e23824b34907d18d6170e9d9))

### Bug Fixes

* **tui:** make pane and session errors actionable ([#67](https://github.com/calops/bkpr/issues/67)) ([cb10c3f](https://github.com/calops/bkpr/commit/cb10c3f90016febe0ebada46fec0a0b1680b0119))
* **tui:** skip redundant clipboard prompts ([5094ab1](https://github.com/calops/bkpr/commit/5094ab1ac48ff9b5f180d773d159bc6c8e74d27d))

## [0.10.0](https://github.com/calops/bkpr/compare/v0.9.0...v0.10.0) (2026-11-22)

### ⚠ BREAKING CHANGES

* **images:** clients must request planus_v1 or planus_v1_sources scenes. The
planus_progressive_v1 encoding (scene version 2 with image descriptors) and
ImageResource requests/payloads are retired and rejected.

### Features

* **client:** add sidebar context menus ([#56](https://github.com/calops/bkpr/issues/56)) ([a2a756e](https://github.com/calops/bkpr/commit/a2a756e371c8b86bd1f0a180f75817cb7f086e06))
* **client:** show agent titles in alerts and recovery ([c4e6edc](https://github.com/calops/bkpr/commit/c4e6edc9811065ab95d75002434cf4768d0fce63))

### Bug Fixes

* **agents:** recover stalled inbox wakes ([be8c5cb](https://github.com/calops/bkpr/commit/be8c5cb754f4009eb2806a4f4b5972fdc83ef5a0))
* **ci:** normalize macOS installer staging permissions ([adaf8e3](https://github.com/calops/bkpr/commit/adaf8e30935b54cc4a1b01522e8f92c591312f47))
* **ci:** use system libiconv in the macOS installer ([f08fa76](https://github.com/calops/bkpr/commit/f08fa76274a412b53c66ea2a1267101332cdff77))
* **client:** keep presenting an image while its replacement loads ([48c79ae](https://github.com/calops/bkpr/commit/48c79aefcc52b345bb617328b6a508b13cd13f8f))
* **client:** make chrome shadows visible on both sides ([#58](https://github.com/calops/bkpr/issues/58)) ([7f669fb](https://github.com/calops/bkpr/commit/7f669fb1c2c4cf6b7699d828910f82c67ecb2cc1))
* **cli:** retain the synchronous session manifest reader ([50c6b7d](https://github.com/calops/bkpr/commit/50c6b7df38cb725e8683bb4159a3fa4fa941b769))
* **core:** confirm scoped process observations ([a8e1278](https://github.com/calops/bkpr/commit/a8e1278a0f426286ab441a599f151c7a35020eaf))
* **daemon:** wait for readiness over stdout ([7ce408c](https://github.com/calops/bkpr/commit/7ce408c049774eb8d05de85150d9eb75f2907903))
* **images:** close the held-image race and keep originals forwardable ([1ccfb42](https://github.com/calops/bkpr/commit/1ccfb42809fd53f52eb48dc3ce2eb713905899c5))
* **macos:** observe daemon readiness and block on request reads ([013e16d](https://github.com/calops/bkpr/commit/013e16de3618c7a30fa6ee03f339d7211513d04c))
* **terminal:** resolve installed terminfo through symlinks ([4633dfc](https://github.com/calops/bkpr/commit/4633dfcb7ed88275aa09764f3ada71c1d09b7d07))
* **tui:** publish committed themes to pane apps ([#60](https://github.com/calops/bkpr/issues/60)) ([974da53](https://github.com/calops/bkpr/commit/974da5324aea022cc466f149b34a185ea3195a90)), closes [#59](https://github.com/calops/bkpr/issues/59)
* **tui:** thin the sidebar bee wings ([#64](https://github.com/calops/bkpr/issues/64)) ([660a529](https://github.com/calops/bkpr/commit/660a529813d35e4b09d4bee006f944ad69b9c8de))

### Performance Improvements

* **core:** scope periodic Linux process scans ([fcae591](https://github.com/calops/bkpr/commit/fcae5918fb5402f6f0464702cc721484a4b6e549))
* **images:** deliver pane images inline, in order with their scene ([f21c8a2](https://github.com/calops/bkpr/commit/f21c8a2d7824d657e81a29f50505ca6786b98c62))
* **images:** forward Kitty image payloads without re-encoding ([8507b85](https://github.com/calops/bkpr/commit/8507b8582db9dccfd48a931e0c3cc514680d4549))

### Code Refactoring

* **images:** remove asynchronous image resource delivery ([bdddcbe](https://github.com/calops/bkpr/commit/bdddcbe0b9548ae482a79aadd7048ba09ebbce2f))

## [0.9.0](https://github.com/calops/bkpr/compare/v0.8.0...v0.9.0) (2026-11-20)

### ⚠ BREAKING CHANGES

* **client:** `ListLayout` adds `StackedCards`; exhaustive Rust matches must handle it. Native family 11 and remote control 2 are unchanged.
* **tui:** `SearchList::apply_theme` takes foreground and background spans. Overlay `Policy` adds `above_modal`. Native family 11 and remote control 2 are unchanged.
* **client:** SearchList::new takes Option<&T> for initial selection. SearchList::apply_theme takes explicit foreground annotations. Native wire family 11 and remote control 2 are unchanged.

### Features

* **client:** add native conversation recovery picker ([6852e6d](https://github.com/calops/bkpr/commit/6852e6d683d60e520759530d69de4fc7a28827bb)), closes [#14](https://github.com/calops/bkpr/issues/14)
* **client:** redraw the logo bee and r ([bc2ceab](https://github.com/calops/bkpr/commit/bc2ceabb4d91ae3affc698f5ae3123920b2b27d5))
* **client:** show a scrollbar for overflowing sidebars ([54f04ac](https://github.com/calops/bkpr/commit/54f04ac5b12f384338ca05d350d85a3f1ab74e5c)), closes [#3](https://github.com/calops/bkpr/issues/3)

### Bug Fixes

* **agents:** accept scoped conversation recipients ([744a572](https://github.com/calops/bkpr/commit/744a572a54b9cc2f5b0ac5c414778e20100194a6)), closes [#27](https://github.com/calops/bkpr/issues/27)
* **client:** center the scrollbar thumb on its track ([01691b7](https://github.com/calops/bkpr/commit/01691b7dba15ddb277b36fea879cb34320bcd496))
* **client:** clarify recovery rows and stabilize sidebar hints ([5b1c273](https://github.com/calops/bkpr/commit/5b1c273772baa0e7f4081385b225c15edd58492c))
* **client:** move the sidebar scrollbar to the right ([674251e](https://github.com/calops/bkpr/commit/674251e47a9cdb4640b58084ad0b98ccf978f346))
* **client:** soften the sidebar scrollbar ([4573b7d](https://github.com/calops/bkpr/commit/4573b7d4394dc85bf714a93f09baad8cfe9e7eeb))
* **tui:** keep default pane cells native over below-background images ([60adc5f](https://github.com/calops/bkpr/commit/60adc5f420ed4a2efaf25cd6febcfc2aaa5641e1))
* **tui:** unify picker presentation and divider gestures ([5cabf66](https://github.com/calops/bkpr/commit/5cabf669485af97961dd13175e84506652360b5e))

## [0.8.0](https://github.com/calops/bkpr/compare/v0.7.1...v0.8.0) (2026-11-19)

### ⚠ BREAKING CHANGES

* **tui:** replace `TextSweep::apply_repeated` with `apply_periodic` and explicit terminal-cell spacing. Native wire family 11 and remote control 2 stay unchanged.
* **terminal:** Rust Surface literals must provide image_manifest, and exhaustive surface, toast and protocol matches must handle the new variants. Native family 11 and remote control 2 remain unchanged; progressive clients require a daemon supporting the new scene and resource operations.
* **tui:** The framework animation API replaces cycle/phase inputs with elapsed durations. AnimationClock::new takes only the sampling interval after now, and elapsed() replaces phase(). TextSweep takes half_width_cells and cells_per_second; apply() takes a Duration. Native wire protocol and CLI are unchanged.

### Features

* **cli:** accept -A for SSH agent forwarding ([a7762db](https://github.com/calops/bkpr/commit/a7762dbd6f7966d5b33a59cd7b4b746914cb14f0))
* **client:** add a second working title wave ([4f32198](https://github.com/calops/bkpr/commit/4f32198870caec76c9ad61caa91c491416d7a747))
* **client:** stop sessions from the sidebar with recovery retained ([a9caff0](https://github.com/calops/bkpr/commit/a9caff08e7558ffd711aa2ef88121426a64871b3))
* **notifications:** publish encrypted UnifiedPush alerts ([f4c9901](https://github.com/calops/bkpr/commit/f4c9901971748e462fe192ae95517642dd764739))
* **terminal:** stream images independently of pane scenes ([5cf11ec](https://github.com/calops/bkpr/commit/5cf11ec937cb61c659aeb3f29ebfb5721a3cb33a))
* **tui:** cache reusable chrome PNGs across clients ([be49e42](https://github.com/calops/bkpr/commit/be49e420c7dbb5fcd2f6b0e7ace570de0e413416))
* **tui:** normalize project title sweeps ([9db5d4b](https://github.com/calops/bkpr/commit/9db5d4b228da0b8f4844dd59793d015476d4c9c2))

### Bug Fixes

* **client:** normalize working wave chroma across hues ([6ac0070](https://github.com/calops/bkpr/commit/6ac0070ff84914d3c84ce7b7a728653d6621b764))
* **client:** saturate working title waves ([7db13db](https://github.com/calops/bkpr/commit/7db13db972f58e236f579c03a42a683d97d70547))
* **client:** widen working title gradient ([fc0dffe](https://github.com/calops/bkpr/commit/fc0dffe99c8bd4a19619f81abcc23dc5565e8a06))

## Unreleased

### Features

* **notifications:** add host-owned UnifiedPush enrollment, encrypted confirmation and durable Web Push delivery. Destination rotation, source filters, muting, revocation and redacted diagnostics use the authenticated host API. Secret-bearing CLI requests can use stdin.
* **client:** animate working titles with two evenly spaced waves in fully saturated, perceptually normalized project colors, with light-theme contrast and constant terminal-cell speed.
* **cli:** accept `-A` as shorthand for `--forward-agent`, matching SSH.
* **terminal:** separate interactive pane scenes from bounded, lossless image streams. Slow image loads show one delayed pane-level indicator without blocking typing or full-resolution viewing.
* **client:** stop a selected local or remote session from its sidebar row with `s` and confirmation, preserving recovery intent without stopping the host daemon or other sessions.
* **client:** share a bounded persistent PNG cache for reusable chrome, including popup and hover corner/shadow materials; reuse preencoded PNGs for terminal uploads without persisting terminal content or resize-specific layouts.
* **client:** widen working-title waves without changing their spacing or speed.
* **client:** add `Ctrl-b r` native conversation recovery with fuzzy search, live/recoverable/unavailable reasons, read-only inspection and exact local/SSH owner routing. Resume uses current native configuration and distinguishes process start from authenticated binding without replaying unknown outcomes.
* **client:** double-click pane dividers to balance their two sides, including both axes at a corner, while preserving nested minimum sizes and unrelated layout ratios.
* **client:** show the current position and visible extent of overflowing sidebar trees in a muted right-edge scrollbar with a thicker thumb centered on its track.
* **client:** include the source session, workspace and agent title in desktop alerts. Show the same agent title in the conversation recovery picker.
* **client:** add sidebar context menus for opening, renaming, folding, closing, and creating workspaces and windows.

### Bug Fixes

* **core:** scope periodic Linux process discovery and cleanup tracking to pane and daemon descendants instead of scanning the host. Preserve full process snapshots at explicit lifecycle barriers.
* **client:** deduplicate transfer-failure notifications and keep technical diagnostics behind Details instead of repeating protocol errors.
* **client:** keep working-title waves vivid across project hues by maximizing in-gamut chroma at a shared sidebar contrast target instead of fixing every hue to the same lightness.
* **agents:** resolve message recipients by launch or uniquely matching live conversation ID within scope, pin retries to their original launch, and distinguish copyable launch/conversation identities in the TUI.
* **agents:** release expired wake batches even when native dispatch is unconfirmed, so later messages can wake the recipient without replaying earlier ones. Restore an exited Omp subscription with bounded backoff.
* **client:** unify Finder, recovery and theme picker cards with tinted input, separated floating sections and complete rounded Unicode fallback borders. Keep contextual shortcut popups above modals, update them from effective bindings, group editor keys, and remove duplicate inline shortcut footers.
* **client:** stop showing routine resize-completion and cancellation toasts; retain rejected and unknown-outcome layout errors.
* **client:** give recovery a full-width aligned list with colored harness icons and details below it; retain saved pane titles as metadata rather than presenting shell names as conversation identities.
* **client:** keep the sidebar refresh-checks hint stable across unrelated registry revisions without relaxing painted-source validation for dispatched actions.
* **client:** bring fancy chrome shadows closer to their edges so they show on both sides without changing the palette.
* **channels:** preserve authenticated SSH attachments and fence queued requests by client process lifetime. Page archive scans, propagate backend failures, and bound uploads that have not been posted.

### Breaking Rust API Changes

* **tui-framework:** `Surface` accepts an explicit optional image manifest; `SurfaceContent` and toast pointer routing add passive-annotation and activation variants. Protocol request/payload enums add image-resource variants. Exhaustive Rust matches must be updated; native wire family 11 and remote control 2 are unchanged.
* **tui-framework:** replace `TextSweep::apply_repeated` with `apply_periodic`, taking explicit cell spacing independently of band width.
* **tui-framework:** `SearchList::new` takes `Option<&T>` for initial selection, and `SearchList::apply_theme` takes explicit foreground/background annotations. Overlay `Policy` adds `above_modal` for independent paint priority. Callers migrate directly; native wire family 11 and remote control 2 are unchanged.
* **tui-framework:** `ListLayout` adds `StackedCards`; exhaustive matches must handle the new presentation. Native and remote wire families are unchanged.

### Security

* **notifications:** `web-push` 0.11.0 retains the accepted `crypto-bigint` advisory exposure pending upstream remediation. See [notification dependency notes](docs/notifications.md#selected-publisher-2026-11-17). A receiving mobile app is still separate work.

## [0.7.1](https://github.com/calops/bkpr/compare/v0.7.0...v0.7.1) (2026-11-16)

### Bug Fixes

* **showcase:** use mandatory native peer notifications ([292a250](https://github.com/calops/bkpr/commit/292a25017427dc24dc7f57d1cc1ae7b0b23aad25))

## [0.7.0](https://github.com/calops/bkpr/compare/v0.6.0...v0.7.0) (2026-11-16)

### ⚠ BREAKING CHANGES

* **agents:** Native wire family 12 requires matching bkpr and bkprd binaries. Direct sends reject the removed delivery parameter; recover sessions explicitly without replacing live daemons.
* **mcp:** default discover_agents omits workspace/window IDs,
timestamps and detailed status fields. Request detail:true to retrieve them.
Native wire family and remote control versions are unchanged.
* **core:** bkprd --socket and --state-root select a host namespace.
Native wire family 11 and remote control version 2 require matching binaries.
Existing incompatible live daemons are not migrated automatically.
* **client:** ProjectSnapshot no longer exposes the backend color_slot Rust/JSON field. Clients allocate presentation colors from repository identity. Native wire family 10 remains compatible through ordinary optional JSON metadata decoding.
* **harness:** Native wire family 10 requires matching bkpr and bkprd binaries for conversation guards and binding compare-and-swap. Incompatible running sessions are not restarted automatically.
* **dev:** OpenCode 1 managed capture and recovery are retired. OpenCode 2 currently runs without Bkpr-managed MCP/capture while proper shared-service integration is designed.
* **harness:** native wire family 9 requires matching bkpr and bkprd executables and restarting daemons from earlier wire families.

### Features

* add durable native harness integrations ([f8d6618](https://github.com/calops/bkpr/commit/f8d661873d6b462686a756913c9bc49bff5518b6))
* **client:** add best-effort desktop alerts ([877ad57](https://github.com/calops/bkpr/commit/877ad5788ff801a56e6d1849b682eb592d7dc5be))
* **client:** animate working sidebar titles ([308d2d6](https://github.com/calops/bkpr/commit/308d2d6317266c5ae7336618a6be86491f464efe))
* **core:** add durable harness notification records ([588e653](https://github.com/calops/bkpr/commit/588e653dc200890095ab5ef11dfce4a399042e67)), closes [#7](https://github.com/calops/bkpr/issues/7)
* **dev:** add harness testing shell and retire OpenCode 1 ([620a8c5](https://github.com/calops/bkpr/commit/620a8c529a6737ae901abd5be0ec2a7e5a2714d9))
* **harness:** integrate native OpenCode and Pi sessions ([7e71a0b](https://github.com/calops/bkpr/commit/7e71a0bbd4dc786a9b1ac5bf584b3d33d6333344))
* **harness:** manage OpenCode 2 through native standalone services ([eb10a4f](https://github.com/calops/bkpr/commit/eb10a4f7f68f28125e50a3104aebcd3c58356a02))
* **tui:** open full images in an overlay with Alt-click ([cdfeb9f](https://github.com/calops/bkpr/commit/cdfeb9fc0135726f1800d54f944db6bc78cbf048))

### Bug Fixes

* **agents:** always request native wakes for direct messages ([44d3dc1](https://github.com/calops/bkpr/commit/44d3dc1f15e43c1c7e370da9b32d71eeb176d16d))
* **agents:** report daemon protocol version in whoami ([130601c](https://github.com/calops/bkpr/commit/130601c7ec967326a0b83b50138a09e9462310dd))
* **ci:** accept declared binary caches for showcase harnesses ([ef6088f](https://github.com/calops/bkpr/commit/ef6088fa95ccd773411b1895cdb5f6e6aea81259))
* **ci:** capture native package binaries with their terminfo ([262201e](https://github.com/calops/bkpr/commit/262201e700000ed31a29c9ebeb982b7ff436af17))
* **ci:** permit isolated showcase namespaces on Ubuntu runners ([262979d](https://github.com/calops/bkpr/commit/262979d2f1529cb6d2e12cc8c23006917c46ffff))
* **client:** ellipsize clipped sidebar names ([1aa44f2](https://github.com/calops/bkpr/commit/1aa44f252ba141e9e42b605125e9fb4bc7746270))
* **client:** own project colors across attached sessions ([fbc2b22](https://github.com/calops/bkpr/commit/fbc2b224e5a3c656181d7611b2d337b02db6f0d9))
* **client:** refresh diagnostics and clip search graphemes ([905432c](https://github.com/calops/bkpr/commit/905432cee02b72365a4914e568f76fa536ac41ea))
* **client:** shorten chrome toggle hint ([2b4b527](https://github.com/calops/bkpr/commit/2b4b5271a3af98db1ea45f87e9ae330fbd76bbb5))
* **client:** speed up sweep and match working status color ([92537ba](https://github.com/calops/bkpr/commit/92537ba4a73df760058e03be6cf897d30f189992))
* **client:** strengthen working-title gradient ([8ff5286](https://github.com/calops/bkpr/commit/8ff5286501bd2a5794962d436136e66233028e43))
* **client:** strip OMP title status prefixes ([0e389b9](https://github.com/calops/bkpr/commit/0e389b9cf98cbd0f85567f55a62973ef3dbf5568))
* **client:** use Nerd Font Git refresh icon ([9677fc3](https://github.com/calops/bkpr/commit/9677fc3d1ae04e41121abc1d88c64540884d78a0))
* **cli:** keep explicit shutdown independent of wire versions ([2696832](https://github.com/calops/bkpr/commit/2696832a2067514411de1ac3a4f32a0ca60a68d9))
* **codex:** advertise Kitty graphics to managed TUI ([35b0971](https://github.com/calops/bkpr/commit/35b0971e72ad19c332a84bdb55f188418d21d9fa))
* **core:** configure Ghostty-derived pane terminfo ([31cee91](https://github.com/calops/bkpr/commit/31cee911d461935358b92b4ae849f70bf106ef1f))
* **core:** share one host daemon across sessions ([ab420b9](https://github.com/calops/bkpr/commit/ab420b958aaa80497a5d6663c259908a396b2667))
* **mcp:** keep routine agent discovery concise ([73483f2](https://github.com/calops/bkpr/commit/73483f2bf0036d2a0a35af7ee2a08d6bdd15e0f4))
* **notifications:** enable every event kind by default ([ce68777](https://github.com/calops/bkpr/commit/ce68777a69a9b55d5106aa5e9b074e55e22db934))
* **omp:** enable images through native terminal API ([466fcf5](https://github.com/calops/bkpr/commit/466fcf57578165a83ae15025596f8a1c842adbc6))
* **protocol:** bound Unix byte paths while decoding ([a567b7f](https://github.com/calops/bkpr/commit/a567b7fca4db9d84b0854bb2c8e17feccc9caf7a))
* **showcase:** include CJK glyphs in isolated captures ([8023dd5](https://github.com/calops/bkpr/commit/8023dd52ad58d752b0c31bf3cc3fa4622862a4af))
* **showcase:** trim unused transparent framing padding ([91eada9](https://github.com/calops/bkpr/commit/91eada98dedf6361fec8d7d82ce82ed1d6d5da3e))
* **terminal:** preserve queued effects when encoding paste ([83d6e25](https://github.com/calops/bkpr/commit/83d6e254ee3124f0e1bf30682ba8663b8117e9dd))
* **tui:** preserve overlay and wide-glyph invariants ([0fdc80d](https://github.com/calops/bkpr/commit/0fdc80dba81023a4ede22973156c04620c4ed277))
* **tui:** prevent atlas-edge bleed around popovers ([ad26851](https://github.com/calops/bkpr/commit/ad26851cfb3844bf146d4b9ae62c900ff2212646))
* **tui:** use whole-grapheme UI geometry ([6bdb294](https://github.com/calops/bkpr/commit/6bdb294b20030a3958b52f9f8b64fb87ad8ce9d4))

### Performance Improvements

* **tui:** negotiate local transports for prepared chrome ([c500e72](https://github.com/calops/bkpr/commit/c500e72357098b1de2683cbfee96a1cf9256b0a6))

## Unreleased

### Breaking changes

* Direct peer messages always request a native wake. Remove the `delivery` parameter, Rust enum and persisted sender choice; obsolete JSON arguments are rejected. Retire the native field slot without changing wire family 11. Durable acceptance remains separate from native wake outcomes, including unobservable acceptance.
* Use one long-lived host/user daemon for all named sessions. Native wire family 11 and remote control version 2 require matching binaries and explicitly fence each session runtime instance. Session stop stays session-scoped; `bkpr daemon stop` explicitly stops the host and all sessions. Existing live incompatible daemons are never adopted, replaced or stopped automatically.
* Native conversation-fenced agent requests and revision-checked binding changes require matching `bkpr` and `bkprd` binaries. Existing incompatible sessions are not restarted automatically.
* Remove `ProjectSnapshot.color_slot` from Rust/JSON metadata; clients assign presentation colors from repository identity.
* Keep default `discover_agents` responses lean: ownership IDs/revisions, timestamps and detailed status now require `detail:true`. Routine listings retain launch/pane IDs, discovery labels, semantic state/readiness and compact CWD/project-name/branch context; full Git/CI remains explicit.

### Features

* Enable attention, error, idle and explicit completion notifications by default while retaining local focused-pane suppression and existing persisted policy overrides.
* Add independent best-effort TUI desktop alerts over confirmed OSC 99, with local physical-focus suppression, owner-qualified click navigation, bounded resources and cancellable local/SSH subscriptions. Keep notification replies separate from pane input; do not require global desktop claims or delivery receipts.
* Add backend-owned harness notifications with pre-coalescing authenticated transition capture, bounded durable history, scoped policy and resumable local/remote subscriptions. Report storage failures and acknowledgeable retention/loss gaps without conflating records with desktop/push delivery.
* Animate visible working sidebar titles with a palette-derived gradient sweep, backed by reusable framework timing/text effects and dormant idle scheduling.
* Add Alt-click full-image viewing through a reusable framework overlay, with aspect-fit resizing, Escape and close-button dismissal, and pinned decoded pixels. Keep ordinary application clicks unchanged without backend or protocol changes.
* Manage OpenCode 2 interactive launches through private native standalone services, with the shared MCP catalog, selected-root capture, native queued inbox wakes and exact saved-session recovery. Preserve native UI, plugins, configuration and explicit external-service or utility modes.
* Add explicit durable native integration installation for Claude, Codex, Omp, Pi, OpenCode 2 and Antigravity, with inspect/dry-run, owned updates/uninstall, native preference preservation and launch-local credentials.

### Fixes

* Remove obsolete quiet-delivery arguments from the real-harness screenshot scenario so native broker calls use the mandatory-notification API.
* Make `bkpr stop` and explicit `bkpr daemon stop` independent of native wire-family matching through frozen, identity-guarded administration. Preserve unrelated sessions, reject changed targets and keep cleanup failures truthful; support already-running binary-native owners through a bounded legacy shutdown bridge.
* Preserve newer-client/older-daemon compatibility for optional schema additions and retired fields. Restore native family 11 for the always-notify update and reserve its removed field slot rather than forcing an unnecessary session recovery.
* Make routine agent discovery useful without full expansion, reusing matching foreground project metadata without cloning repository/provider snapshots or triggering extra Git/CI work.
* Keep the host daemon alive when its final session closes, preserve session-local attachment/takeover authority across local and remote targets, and open new sessions through the existing host process rather than starting a daemon per session.

* Keep CI-only npm manifests, dependencies and release configuration under `.github/`.
* Remove stray border fragments around sidebar popovers by keeping stretched-edge filtering inside its atlas tile, preserving shadow strength and cached straight-edge rendering.
* Allocate project colors in the terminal client across all attached sessions and hosts, sharing canonical linked-worktree identities without backend presentation ordinals.
* Give Pi a distinct harness icon color instead of sharing Omp's palette role.
* Shorten the rendering-mode hint to “toggle fancy chrome”.
* Ellipsize long sidebar session, workspace, window and pane names at complete Unicode grapheme boundaries, preserving status indicators and working-title animation geometry.
* Use whole-grapheme UI cell geometry for joined emoji, variation selectors and flags, keeping sparse repaints, sidebar status, text-input carets and search highlights aligned without changing canonical pane scenes.
* Include the serving daemon's native wire family as `protocol_version` in compact and detailed `whoami` replies.
* Strip OMP's leading pi/status decoration from recognized harness titles in sidebar, pane captions, popups and finder, preserving raw titles and ordinary program text.
* Make the working-title gradient more visible with a wider band, a 1.5-second cycle and the working status icon's palette color.
* Enable inline images in managed OMP through its native graphics capability API, preserving explicit protocol overrides without spoofing terminal identity.
* Use a Nerd Font progress-clock icon for refreshing Git metadata, keeping the branch icon's visual footprint and text alignment.
* Give the managed Codex TUI a launch-only Kitty identity override for native image discovery, leaving its app-server and other harnesses unchanged.
* Reject oversized JSON Unix-byte paths while decoding rather than buffering the complete path value first, preserving exact accepted path bytes and schema shapes.
* Keep pending terminal device replies separate from paste bytes; preserve queued effects and their resource accounting when encoding plain-text or MIME paste.
* Keep overlay modal ordering consistent when policies change, and erase complete intersected wide glyphs when framework text or clear operations replace only part of a glyph.
* Refresh open finder diagnostics on metadata-only changes without losing the query or selected pane. Keep clipped search queries on complete grapheme boundaries and share their paint/highlight geometry.
* Treat disappearing procfs processes as absent during native observation, preserving errors for genuine I/O failures and the independent immutable birth check for owned roots.

### Maintenance

* Publish pane snapshots and PTY writer receipts through shared protocol types, preserving borrowed backend storage and owned client decoding. Reuse protocol transport payload limits instead of duplicating them.
* Ship Ghostty-derived `bkpr` terminfo and its source, with matching device-reply patterns. Configure pane database lookup in the backend while preserving user search paths and the existing `TERM` value.
* Keep server JSON helpers test-only and stabilize its native startup fixture with a blocking shell builtin instead of fork/exec polling.

### Documentation

* Record the backend notification architecture, in-daemon durable delivery, desktop presentation and UnifiedPush-first mobile plan in `docs/notifications.md`.
* Add a user-focused README and automated real Pi–Claude communication showcase, with Codex in another window and an isolated SSH session. Preserve the raw capture inside a thin sidebar-colored rounded frame, smooth bevel and transparent soft shadow; retain the technical reference and explicit native fixture consent.
* Generate a fresh screenshot for each published release and replace the image hosted through artifact-based GitHub Pages; keep screenshots out of Git and expire CI artifacts after one day.
* Document protocol, core, terminal-engine, TUI-framework and client public consumer contracts and enforce missing API documentation at compile time. Add crate-local guidance and shared code-quality/context-loading rules.
* Document daemon startup, headless defaults, owned shutdown and initial geometry units; add server crate guidance.

## [0.6.0](https://github.com/calops/bkpr/compare/v0.5.1...v0.6.0) (2026-11-10)

### ⚠ BREAKING CHANGES

* **agents:** Native wire family 8 requires matching bkpr and bkprd binaries. Agent/control outputs are compact by default; use explicit detail, full replies and body/result pagination. Existing incompatible sessions are not restarted automatically.
* **core:** the exported fixed-count admission constants are removed from bkpr-protocol. Native wire family 7 and operation encodings remain unchanged.
* **ci:** `bkpr` and `bkprd` require matching native wire family 7. Existing family 4/5/6 sessions need their matching old client or an explicit stop before upgrading.
* **client:** Remove `Ctrl-b w`, `Ctrl-b W` and `Ctrl-b o` chooser shortcuts and their dedicated forms. Use the sidebar or finder instead.
* **client:** Ctrl-] no longer detaches. Use Ctrl-b d. Prefix b/S, c/N, r/p and !/X are removed; use Ctrl-Space and sidebar n/N/r/x instead.

### Features

* **ci:** restore GitHub checks and PR cards ([88902be](https://github.com/calops/bkpr/commit/88902be428c62d109848714026bfd1ca3bc59dce))
* **client:** group related keybinding hints ([df89ad9](https://github.com/calops/bkpr/commit/df89ad99c7b8fa8919f4a443a3a031d46c82dcb9))
* **cli:** generate shell completions from clap ([9a42800](https://github.com/calops/bkpr/commit/9a4280014c406fff49f2094b52c3b2cc8732a51c))

### Bug Fixes

* **agents:** bound tool output and release retired resources ([6556b97](https://github.com/calops/bkpr/commit/6556b9756a0685ace3495d8ca3340cd35c9571b9))
* **client:** keep sidebar status icons inside viewport ([41bb5ed](https://github.com/calops/bkpr/commit/41bb5edf0937f514c6df85df39ca1efd21169d84))
* **client:** preserve sidebar separator and highlight ownership ([7513b13](https://github.com/calops/bkpr/commit/7513b137ffee91636f4e8b6b1cb5d8ea7e18c1a8))
* **client:** refine grouped hints and remove chooser shortcuts ([cdf88d1](https://github.com/calops/bkpr/commit/cdf88d1df10bf12dbfaa7b76ae5efb1e5888aec6))
* **client:** settle held keys on terminal focus loss ([a82aec4](https://github.com/calops/bkpr/commit/a82aec4577328ce1d70be1dac9686cf86d41af3c))
* **cli:** make help concise and task-focused ([11b88e2](https://github.com/calops/bkpr/commit/11b88e2e6f6d581690e609ce35a1af9b9f85a69a))
* **core:** remove fixed pane and attachment ceilings ([2318408](https://github.com/calops/bkpr/commit/23184081ab252af1c69040b4cf88d43969555293))
* **git:** isolate refreshes and stabilize cached metadata displays ([3113c65](https://github.com/calops/bkpr/commit/3113c65479fc6367bd5007da28d8d88abd3e7639))
* **tui:** clear complete sidebar frame gutter ([740507b](https://github.com/calops/bkpr/commit/740507b25426cdb89fbd73d6b969d9e363147dac))
* **tui:** crop sidebar-adjacent frame gutter ([7d833a6](https://github.com/calops/bkpr/commit/7d833a6a0e3d33643386632c6540e0a885f908ce))
* **tui:** preserve sidebar frame bevel and shadow ([d486adf](https://github.com/calops/bkpr/commit/d486adf74264e989cd691945bb9418749f00d462))

### Code Refactoring

* **client:** separate sidebar management from prefix commands ([dd56c77](https://github.com/calops/bkpr/commit/dd56c773ca171390a44e1b94c690f0bfdc9af58d))

## Unreleased

### Breaking changes

* Remove the `Ctrl-b w`, `Ctrl-b W` and `Ctrl-b o` chooser shortcuts and their dedicated forms. Use the sidebar or finder instead; keep the directory-choice overlay for reopening an unavailable pane.
* Native wire family 8 requires matching `bkpr`/`bkprd` binaries. Agent/control replies are compact by default; full metadata/body reads require explicit detail, pagination or `--reply full`. Existing incompatible daemons are not restarted automatically.

### Fixes

* Bound MCP tool output, shorten shared instructions and return IDs/revisions instead of whole registries. Add filtered inspection, trimmed revision-fenced viewport pages, complete message body pages and authenticated temporary result expansion.
* Separate unread summaries, explicit processed acknowledgements and quiet delivery; release expired wake claims without replaying ambiguous wakes. Keep historical delivery receipts and recovery metadata.
* Reap verified adopted zombies while panes remain alive, retain birth-bound root ownership through sampling gaps, retry faulted-pane cleanup and narrow window-close reservations.
* Recognize native Claude installer paths, expose body-free first-prompt and OSC status-change observations, and add private bounded lifecycle diagnostics without logging prompts, argv or message/terminal bodies.
* Mute grouped-hint separator punctuation without dimming literal punctuation keys. Shorten descriptions, group workspace folding and sidebar exit bindings, and label `Ctrl-b x` as “remove from layout.”
* Keep sidebar activity icons in the full text viewport by making only the flat exterior matte of the adjacent straight rich frame transparent; preserve its bevel, inner shadow, corners and internal opaque seams.
* Keep the sidebar separator column on the sidebar background in both rich and plain rendering, independently of pane frame colors.
* Extend sidebar item highlights across the first padding cell and shared separator, preserving the full two-line item background.

## [0.5.1](https://github.com/calops/bkpr/compare/v0.5.0...v0.5.1) (2026-11-06)

### Bug Fixes

* preserve layout text through native Shift encoding ([713d00b](https://github.com/calops/bkpr/commit/713d00b0c516f025a3e3741e610a6cbdc34c9f32))

## [0.5.0](https://github.com/calops/bkpr/compare/v0.4.2...v0.5.0) (2026-11-06)

### ⚠ BREAKING CHANGES

* **client:** Spinner::new now requires a static frame slice. Callers choose spinner glyphs instead of relying on framework-owned frames.
* **client:** use `bkpr_client::run_sessions` with `SessionTarget` instead of separate local/remote TUI entrypoints. TUI `-s` accepts `host:name`; use `local:` to keep literal local colons. Utility target names stay literal.
* **client:** terminal scene surfaces now include a per-client palette override; surface constructors must set the palette field.
* **control:** MCP control now accepts {operation,arguments,scope?} instead of recovery-only {request:...}. Explicit input.* operations use the separate terminal_input tool.
* **client:** Replace `--ssh` with `-r`/`--remote` and `--helper` with `--remote-bkpr-bin`, including headless remote commands. No aliases or host:session grammar are retained.
* **tui:** Physical-input consumers must handle `ClientEvent::Mouse` and `InputPart::Mouse` with explicit SGR button/action metadata.
* **core:** `PaneSpawn` now accepts `panes` and `layout` and returns `created_panes`. Native wire family 6 requires matching client/server binaries; existing incompatible sessions are not restarted.
* **protocol:** Wire family 5 requires matching client/server binaries.
Existing version-4 sessions remain usable with their old clients; new
clients refuse them without restarting daemons or replaying requests.
* **tui:** ProjectSnapshot adds the public color_slot field. UiSurface::apply_theme_with_backgrounds is replaced by apply_theme_with_colors, accepting explicit foreground and background spans; all workspace callers are migrated.
* the Rust Cell.text field is CompactString rather than String; JSON consumers are unchanged.
* **tui:** SurfaceContent adds CellsClipped. Exhaustive scene-content matches must handle clipped cell surfaces.
* **context:** `bkpr context` now returns one live pane context, not the whole registry. Use the versioned `inspect` request for registry snapshots.
* **recovery:** the registry now writes version 3. Older daemons can't read updated records.
* **ssh:** control protocol 4 requires launch-local agent source publication during client activation.
* Protocol 3 replaces the single workspace layout with owned windows. Existing daemons need a fresh matching runtime; schema-1 metadata upgrades only when ownership is unambiguous.
* replace the combined prototype with bkpr/bkprd and version-2 control; remove the old daemon and request interfaces.
* legacy commands, plugin integration, Zellij runtime and old package outputs are removed from this replacement branch. The native executable currently exposes daemon, TUI, request and keyboard operations; remaining product services are developed against the new pane-first model.
* **agy:** Bridge readiness uses notification_transport instead of future_turn_transport. AGY peer notifications can now steer active turns.
* **agy:** Relay protocol 4 requires an explicit broker restart and managed harness relaunches. Existing brokers are never replaced automatically.

### Features

* add keyboard and mouse pane resizing ([ad02b86](https://github.com/calops/bkpr/commit/ad02b86b7e734e7db76bea8189d3a0738eb232f6))
* add pane-first workspaces and a native TUI client ([aca5ca5](https://github.com/calops/bkpr/commit/aca5ca50346421811f0137b85a704125be15eff5))
* add per-view native terminal search ([2295a5f](https://github.com/calops/bkpr/commit/2295a5fad277f4e628c9b27a47942b2ce33264c3))
* add per-view terminal selection and copy ([5f57cad](https://github.com/calops/bkpr/commit/5f57cade38a919410e47f93c87e55ea04a6a541f))
* add per-view TUI scrollback navigation ([b70076e](https://github.com/calops/bkpr/commit/b70076ec79591f2bf4d32c958ad490766897ae74))
* add persistent installs for Claude, omp and AGY ([1e2ba2c](https://github.com/calops/bkpr/commit/1e2ba2c417586384bb2706ba574be7918e54c8f4))
* **agy:** add relay integration and MCP installation ([a651a89](https://github.com/calops/bkpr/commit/a651a89723b90cf95a0bf2bfd0264e35bb2807fa))
* **agy:** prefer active-turn peer notifications ([6095b4f](https://github.com/calops/bkpr/commit/6095b4fdf05fa8d1eaf2e17e9f20962c1cda25b3))
* **client:** add independent multi-session attachments ([329ca83](https://github.com/calops/bkpr/commit/329ca837cb045d79b445fe5a441cba7c3943d2c7))
* **client:** add live theme selection and resume typing from scrollback ([62be190](https://github.com/calops/bkpr/commit/62be190e2467f49154eefc84da6061e372cdaad8))
* **client:** attach the TUI directly to remote sessions ([476e6eb](https://github.com/calops/bkpr/commit/476e6eb3b67cf9e7ffcd4567a648099d71ad0306))
* **context:** bind native exec snapshots and live pane identity ([43798ec](https://github.com/calops/bkpr/commit/43798ec4587de3be34d82195c71e6a6a46c8209d))
* **control:** expose discoverable CLI and MCP operations ([b41d187](https://github.com/calops/bkpr/commit/b41d1873921f1eb116df2eec2f5b0654c54b80cb))
* make TUI startup and pane reopening usable ([a387cde](https://github.com/calops/bkpr/commit/a387cde56430665b52d8734fd71f4fd2afce08ff))
* **recovery:** resume native harness conversations with fresh authority ([20d9574](https://github.com/calops/bkpr/commit/20d957461da0327f9ac5e930209d32b3f704aafb))
* **relay:** steer Omp and Claude at native turn boundaries ([cd242e7](https://github.com/calops/bkpr/commit/cd242e769cb644fa71bad2ed4407720ba2e91e4b))
* **remote:** connect to existing sessions over SSH ([2785501](https://github.com/calops/bkpr/commit/2785501c27fe96f0b6ba5e11fea807bc8170de9d))
* restore local project metadata ([12b1013](https://github.com/calops/bkpr/commit/12b1013c355276bb014016311ab1f9f541c739ef))
* restore native agent communication ([96370f3](https://github.com/calops/bkpr/commit/96370f367c59accd3a4a297784b8f6aaefc08cea))
* restore native harness capture ([1f09f5a](https://github.com/calops/bkpr/commit/1f09f5ab941d37b3f26e8b36dd6df66d2de474b0))
* restore native session and workspace workflows ([c5f9623](https://github.com/calops/bkpr/commit/c5f9623d13ccf94e1b8f6d0223187a9ce56b9c85))
* restore owned workspace windows and session closure ([0105d29](https://github.com/calops/bkpr/commit/0105d299ba91be58d2f32f4b09d08ac28bfd3709))
* reuse focused overlays for pane and workspace rename ([ff99c8c](https://github.com/calops/bkpr/commit/ff99c8c8957a5d972246ce56e9dfe3dababc6f9a))
* **server:** expose immutable daemon spawn defaults ([df77ada](https://github.com/calops/bkpr/commit/df77ada3946726ba55bf6f54f5ec5b651e626746))
* **session:** restore shells and active harnesses on cold startup ([92ee87d](https://github.com/calops/bkpr/commit/92ee87d5689178ba2f173dfea6c045219230abc3))
* **ssh:** forward agents through the owning daemon ([0b38e46](https://github.com/calops/bkpr/commit/0b38e468b06286bdff22fd1199eb6262a0e9a420))
* **tui:** restore contextual chrome and terminal-aware colors ([6cf9d0e](https://github.com/calops/bkpr/commit/6cf9d0e95e3b6ca691cb7db259a1f792adaae95e))
* **tui:** restore main-aligned finder cards and raised overlays ([101aa47](https://github.com/calops/bkpr/commit/101aa474c001bb83fcee4a12a36933338b9a4ace))
* **tui:** restore sidebar metadata and project colors ([5c0a8ad](https://github.com/calops/bkpr/commit/5c0a8adb4dc76632cb85446e48ca7034f0f348f2))
* **tui:** show transient notices as dismissible toasts ([c203ace](https://github.com/calops/bkpr/commit/c203aceada4aa8a1f56539289bf91ca2b04f0307))
* **ui:** add structure to naming overlays ([b49160f](https://github.com/calops/bkpr/commit/b49160f7e58909925c79bb13e531f1a8b342617c))
* **ui:** default new sessions to rounded full frames ([e723496](https://github.com/calops/bkpr/commit/e7234969b537300d4f1abc8919ceaf94d0530fd7))
* **ui:** join sidebar hover items with raised details cards ([c87100f](https://github.com/calops/bkpr/commit/c87100f066c48484a516e345b27a388608d8b876))
* **ui:** merge cached recessed pane frames ([f94c048](https://github.com/calops/bkpr/commit/f94c0487f72429ece383cd8c2f78d475a8e522c5))
* **ui:** render cached bee and hive markers ([a447e58](https://github.com/calops/bkpr/commit/a447e58aae19944b08cf27ad8f6491f602c86062))
* **ui:** render finder and forms as raised tinted cards ([63b97ee](https://github.com/calops/bkpr/commit/63b97ee0fc9e5fd79ac885ed3ae7757a3fdcc44c))
* **ui:** render hint cards as raised palette-aware surfaces ([8f7ee10](https://github.com/calops/bkpr/commit/8f7ee10e4e9e00fd3c42165231ddac32faf8d5bf))
* **ui:** toggle graphical pane borders with Alt Shift B ([8694841](https://github.com/calops/bkpr/commit/8694841559d697e8dc4e08f1029777f06b5cb3a1))

### Bug Fixes

* **build:** reuse the validated native engine in just recipes ([61b8a79](https://github.com/calops/bkpr/commit/61b8a79cb5733f007ee538924aa42cd3061d469a))
* **client:** refine session tree presentation ([42c3de6](https://github.com/calops/bkpr/commit/42c3de6d0dc5de30220a46329a5e2d94f1a28b18))
* close completed shell projections and retire input cleanly ([fa2d970](https://github.com/calops/bkpr/commit/fa2d9704fa2506582c0d0ac5ddd467a5d538f400))
* **core:** create panes with their final layout atomically ([b6c329c](https://github.com/calops/bkpr/commit/b6c329c7e0c3ec7a835bee199d36d77f2d7eed19))
* **core:** publish effective native pane titles ([643b217](https://github.com/calops/bkpr/commit/643b217050d8d9f0df4cbfdabf61784901f0a52a))
* **deps:** pin native bold and faint rendering fix ([766c161](https://github.com/calops/bkpr/commit/766c161fb01660da6c156c02e10429fe5a3f93b1))
* eliminate full-screen scene and rendering bottlenecks ([c572794](https://github.com/calops/bkpr/commit/c572794f33be35f0e1563e61e622aa4fbaa64e8c))
* preserve keyboard layout for modified keys ([a7a260a](https://github.com/calops/bkpr/commit/a7a260ae2846d82982a931ebc3e4f8f00b3a0bb0))
* **relay:** complete startup locking for idle shutdown ([bd418d6](https://github.com/calops/bkpr/commit/bd418d60d456d70621fd81ff56f1af39c4def91b))
* remove blocking scene polls and full-screen typing repaints ([bfd52ef](https://github.com/calops/bkpr/commit/bfd52ef74fa3030e6d3285ac6ed48bf9f8624ebc))
* **session:** exit cleanly on expected shutdown ([62fcf99](https://github.com/calops/bkpr/commit/62fcf99b8824a3233a47fd6dec7c95d57e3144a0))
* **tui:** preserve sidebar graphics and focus through navigation ([8b3145c](https://github.com/calops/bkpr/commit/8b3145ce7ce742d99205f5ec5e6d637baa63fa51))
* **ui:** balance form padding and accent finder borders ([65db355](https://github.com/calops/bkpr/commit/65db35590124e8450e2b5fbee01d6428fd4a5e0e))
* use a stable launch-local MCP name ([47cf655](https://github.com/calops/bkpr/commit/47cf65527c13818fe444c6fc17dd85daea7c0b87))

### Performance Improvements

* **engine:** avoid redundant cell grapheme queries ([e13b4e3](https://github.com/calops/bkpr/commit/e13b4e3007f13da0d42b4437518527b1fd44e1ed))
* keep short terminal cell text inline ([d4c4562](https://github.com/calops/bkpr/commit/d4c456216090978b03fcff614578fc4b922f262f))
* **protocol:** replace native JSON IPC with Planus ([22b8fdc](https://github.com/calops/bkpr/commit/22b8fdc3e7aab0070307b656449f6a9d9c0c31b5))
* **protocol:** reuse scene encoder run buffers ([7b124fa](https://github.com/calops/bkpr/commit/7b124fa5710eeb98133ff73857ae7476630198df))

### Code Refactoring

* replace Zellij companion with native pane runtime ([773bf77](https://github.com/calops/bkpr/commit/773bf775422350a505dccb619513bd6ac7fe7c91))

## Native implementation development notes

These notes describe the native replacement. Versioned release entries are
generated above this section by the release workflow. The former Zellij runtime
is not retained as a backend or an upgrade path for existing sessions.

### Packaging and releases

* Restore sandboxed native Nix packages and app outputs for x86-64 Linux, ARM64 Linux and ARM64 macOS. Ship matching `bkpr` and `bkprd` executables together and cache the pinned Ghostty engine separately.
* Restore the three-platform Cachix build, immutable Conventional Commit version tags and manual release preview. Branch dispatch validates the same packages without promoting `unstable` or publishing notes; tagged publication remains gated on every platform build.
* Keep automatic versions in `0.x`, including the breaking native replacement. Earlier releases and their sessions belong to the former implementation; running native daemons also retain their existing code until explicitly restarted.
* Return distribution to Nix-only; remove Linux tarball/Debian generation, asset publication and existing-tag backfill plumbing. Leave previously published release assets unchanged.
* Move native packages into self-contained nixpkgs-style folders with released source/Cargo pins and ordinary `callPackage` arguments. Keep checkout overrides in the flake and select `bkpr` as the package's main program.
* Keep build/cache and tagged release notes publication in one workflow graph, gated on all three platform builds and packaged executable loader checks. Keep manual version/tag planning separate.

### Fixes

* Settle held keyboard input when the physical terminal loses focus, including inactive sessions, instead of waiting forever for a compositor-swallowed key-up. Keep releases on their original pane/view behind accepted paste/input, retain blocked cleanup ownership, fence retired generations and consume late hardware releases without duplicate delivery.
* Reuse the validated native engine in `just build`, `just run` and `just test`. Re-extract, patch and prepare it only when missing or invalid instead of refreshing native inputs on every invocation.
* Route Omp tools through the shared launch-local MCP server and include communication guidance as a private package skill. Remove Omp-specific tool registration/schema conversion; keep the extension for native conversation binding and step-boundary notifications.
* Reap explicitly terminated pane processes before stopping their PTY writer. `portable-pty` emits newline/VEOF on writer drop; those bytes must not reach a still-live application or pending shell command.
* Use the stable launch-local MCP name `bkpr` for Claude, Codex and Omp instead of a launch-ID suffix. Keep authentication launch-scoped and persistent configuration untouched.
* Preserve the active keyboard layout when decoding Kitty control keys instead of substituting the alternate PC-101 key. Fix AZERTY Ctrl-W becoming Ctrl-Z while ordinary text remains correct.
* Mark Shift consumed when it produces layout-dependent printable text before native keyboard encoding. Preserve raw modifiers for enhanced shortcut/event reporting, reset consumption between events, and keep Ctrl/layout identity and navigation semantics intact. Fix AZERTY punctuation reaching Neovim as the unshifted character without application- or character-specific mappings.
* Explicitly shut down the remote disconnect fixture's socket instead of relying on its last descriptor closing. Keep a duplicate descriptor open to cover concurrent fork inheritance without sleeps or weaker lifecycle/authority assertions.
* Create one or many panes together with their final window layout through request-local references. Remove the TUI's spawn-then-layout workaround; validate the complete batch before execution, reserve capacity/ownership, publish once after durability, and reap unpublished children after startup or commit failure.
* Publish current OSC 0/2 pane titles consistently through inspection, context and registry subscriptions, including hidden panes. Keep explicit names pinned, preserve naming intent across restart, and never persist transient terminal titles or infer harness status from them.

### Performance

* Keep short terminal-cell graphemes inline with `compact_str`, avoiding their individual text allocations during extraction, cloning and client scene expansion. Preserve arbitrary Unicode through heap fallback. Matched release benchmarks and remaining CPU gaps are recorded in the engine report; no frame cap, extra delay or slower recognition polling is introduced.
* Cover final combining and long Unicode grapheme output after a partial-buffer native PTY exit with an actual lifecycle regression.
* Replace native JSON request/response, pane-scene and client-lifetime streams with typed Planus binary messages. Keep scene reception zero-copy through shared byte slices; validate complete updates before expanding cells/resources or changing the displayed baseline. CLI/MCP/provider and persistence JSON remain separate boundaries.
* Wire family 5 requires a matching client/server pair. Reject incompatible families, required capabilities and malformed unions before dispatch; preserve existing sessions, typed shutdown outcomes, cancellation and non-replayable mutations. Do not automatically restart a live version-4 daemon.
* Reduce native snapshot extraction work through the existing SDK's raw-codepoint and reusable UTF-8 APIs instead of repeatedly querying and converting grapheme codepoints for every cell. Preserve Unicode clusters, native widths, image placeholders and snapshot cadence; matched client-plus-daemon release CPU results are recorded in the engine report.
* Reuse response-local text, layout and row-offset buffers when encoding Planus scene runs instead of allocating and dropping buffers for every style/link span. Preserve empty-cell, Unicode, delta and resource semantics; matched replay CPU falls without adding a frame cap, delay or dependency.

### Discoverable control

* Share a typed operation catalog between `bkpr api help/schema/call` and the launch-local MCP. Generate argument and result schemas with maintained Schemars types; expose existing workspace/window/pane lifecycle, atomic batch placement, layouts, recovery and complete visible-frame text reads without a second dispatcher or spawn subsystem.
* Expose text, bracketed paste, native key events and raw bytes through a separate `terminal_input` MCP tool. Preserve exact input, explicit submission, private temporary views, client takeover and launch End/process-exit revocation at native writer admission. Keep successful input receipts after cleanup and failed/unknown outcomes nonreplayable.
* Keep process observation off registry writer locks, fence scoped targets before execution and publication, and validate each batch child before starting it. Do not export another workspace's registry metadata or borrow a human client's size, focus, view or clipboard authority.
* **Breaking:** replace recovery-only MCP `control {request: ...}` with the discoverable `{operation, arguments, scope?}` envelope. Native wire family 6, remote control 1 and durable schema 4 remain unchanged; older live daemons may reject new operations and are never restarted automatically.

### Development checks

* Keep the authenticated native-capture fixture stable with a private blocking pipe instead of repeatedly forking `sleep` during process inspection. Wait for the nested fixture to finish before binding, and assert recovery snapshots outside the registry mutex so a failure cannot poison cleanup. Production foreground validation and automatic-resume policy are unchanged.

### Breaking branch replacement

* Replace the previous runtime with seven focused crates: `bkpr`, `bkpr-client`, `bkpr-tui-framework`, `bkpr-server` (the `bkprd` executable), `bkpr-core`, `bkpr-protocol` and `bkpr-terminal-engine`. There is no legacy launcher, plugin, binary alias or compatibility track.
* Advance native wire family 5 → 6 for batch `pane_spawn` and explicit placement. Return `created_panes` reference-to-ID mappings; require a matching client/server pair and leave existing incompatible sessions running without automatic restart. Durable schema 4 is unchanged.
* Remove the old host-runtime flake input, WASI build/export paths and sibling-runtime recipes. Native packages now use a reproducible, offline Ghostty dependency closure; the default devshell keeps the incremental Cargo development path.
* Expose the native daemon, TUI, typed version-6 protocol and keyboard client. Backend-owned workspaces contain independent windows/layouts and owned panes; layout-only removal or client detach does not terminate a process. Layouts, directories and authenticated harness recovery intent persist, but running processes and terminal contents do not. Forge/CI services remain unavailable.
* Native acceptance and remaining limitations are recorded in the engine report. Publication does not replace installed applications or restart live sessions.

### Remote sessions

* Attach multiple local and existing remote sessions in one TUI with repeated `-s`. Use `host:name` for SSH, `local:name` to escape local colons, and `-r HOST` as the invocation-wide default host. Utilities remain single-target with literal names.
* Keep one independent no-PTY OpenSSH/Yamux connection and remote helper per remote attachment. Preserve native process-bound authority, pinned identities, bounded admission, exact binary scenes/input/clipboard and unknown mutation outcomes without replay.
* Present one owner-qualified session/workspace/window/pane tree with a blank line between sessions and continuous multi-window connectors. Keep passive navigation and popovers metadata-only; route explicit actions through their original owner and generation. Use the beekeeper session icon, neutral two-cell `` window icons, ancestor-only bright guides and a full-width highlight covering both focused-pane rows.
* Keep remote session names on the left and hosts right-aligned. Mute healthy host labels without an up badge; replace their network icon with a colored Nerd Font spinner or network-off error icon when needed.
* Prepare local targets off the UI thread after terminal setup, once per invocation. Discover authoritative defaults before one-shot activation/takeover; remote-only startup needs no local HOME, CWD, daemon or session state.
* Keep initial connection failures visibly offline for manual retry. Reconnect previously active attachments after transport loss without replaying input, bootstrap or takeover. Remove intentionally detached/ended sessions and exit when the last target ends; reject replacement logical identities instead of adopting them.
* Share physical theme, rendering preference, sizing, device routing and transient toasts across attachments. Keep native resource IDs and held-button releases qualified by their originating attachment.
* Preserve native retirement received before activation as a typed outcome, not a reconnect failure. Isolate transport cleanup under a child cancellation token so a failed SSH attempt cannot cancel its coordinator generation and hide its error.
* Keep headless identity inspection, persistent JSON-line control and one-shot managed requests. EOF detaches only the client; explicit takeover reports its reason and unexpected loss remains a failure.
* **Breaking:** replace the separate local/remote TUI entrypoints with `bkpr_client::run_sessions` and `SessionTarget`. Named TUI targets now interpret host prefixes; use `local:` for literal local colons. Native family 6, remote control 1 and durable schema 4 are unchanged.
* **Breaking:** `bkpr_tui_framework::Spinner::new` now takes a static frame slice. The framework owns scheduling; clients choose animation glyphs.

### Daemon spawn defaults

* Publish immutable command, cwd, home and isolation defaults beside `SessionInfo`, preserving native path bytes without exporting environment variables or launch credentials.
* Capture current daemon startup configuration once, including headless daemon `SHELL`. Keep missing defaults explicitly unavailable; never infer them from saved or running pane commands, and never execute a program on a headless metadata query.
* Permit authenticated identity/defaults reads before client activation, including after persistence failure. Preserve token, native peer and lifetime checks, mutable-operation gates and takeover ordering without new per-key checks, wire-family changes or durable records.

### Native named sessions

* Restore `--session/-s` with default `bkpr`, exact UTF-8 names and separate daemon/state roots. Add read-only `bkpr list` and explicitly targeted `bkpr stop`; serialize concurrent bootstrap and validate stored/live identity without automatically restarting a live incompatible server.
* Add process-bound, ephemeral client registration and a dedicated lifetime stream. Initialize the TUI before one-shot `-d/--detach-others` activation; revoke other attachments without closing programs or layouts, waiting for their acknowledgement, or detaching clients that arrive later.
* Bind managed views, queued native callbacks, device grants and sizing to revocable client authority. Retire it on EOF, owner exit or detach, including fork-inherited lifetime sockets. Inject trusted logical session ID/name snapshots before pane exec.
* Move daemon bootstrap out of the terminal-client library into the launcher. Keep headless tools nonbootstrapping, separate lifetime/watch/input admission, and keep process/CWD scans off managed per-key authentication.

### Native pane context

* Inject canonical immutable session, pane and workspace identities before every native exec. Reserve automatic workspace names before process startup, include pending names in metadata-only creation and release failed reservations without blocking unrelated workspaces.
* Replace the old whole-registry context forwarding helper with typed live `context` queries. Default selection verifies the caller's process birth, ancestry and controlling PTY; explicit `--pane` selects exact same-user live metadata. Add compact `--json`, keeping default output indented and headless.
* Read current labels and execution membership without trusting inherited names, client focus or borrowed projections. Reject stopped/closing/foreign/nested-PTY contexts; retain immutable old process snapshots after rename or membership changes. No native settings, input/view authority, persisted credentials or new dependencies are introduced.

### Native SSH-agent forwarding

* Give ordinary managed panes a stable daemon-owned agent socket. Select the latest live activated attachment, including explicit absence; registration and unselected detach do not reroute signing. Retain the listener at zero clients and fall back only when the selected attachment retires.
* Forward opaque bidirectional streams without parsing extensions, framing limits or approval timeouts. Fence retired connections before further I/O and never replay a partial signing request against a new source.
* Bound buffering, connection admission and filesystem/connect work independently of terminal input/rendering. A stuck upstream pathname cannot stall established streams, route revocation or reactor shutdown.
* Keep isolated fixture panes credential-free, preserve raw Unix paths, hold an explicit advisory socket lease and remove only owned socket inodes. Reserve companion-path space before named startup; never modify persistent SSH/Git settings.
* Protocol 4 adds one-shot launch-local agent source publication to authenticated client activation. Use a matching fresh client/server pair; incompatible live daemons fail closed rather than being restarted.

### Owned workspace windows and session closure

* Own each workspace in one session, with independent windows and explicit terminal membership. Reject foreign-window/workspace layout borrowing; keep active-window choice per client and destructive changes revision-guarded.
* Restore separate full-window terminal creation rather than substituting a split. Create optional-name workspaces and their initial window/terminal atomically; choose collision-free names on the backend and preserve exact native directories.
* Close windows/workspaces by terminating their owned executions, including hidden or unprojected terminals. Cascade normal last-shell exit into workspace and final-session closure, notify attachments and reap residual administrative executions without requiring client acknowledgement. Detach, layout-only removal and initially empty headless startup remain nonterminating.
* Drain deferred sibling completions after close reservations, retain de-owned exit receipts and bound final-response delivery with an absolute nonblocking write deadline. Cancel retired client snapshot generations and settle accepted policy revocation before shutdown detach.
* Distinguish typed `session_closing` admission rejection from requests whose dispatch began. Preserve successful responses, durable failures and unknown mutation outcomes; never infer safety from error text or global closing state. Drain decoded startup-cancelled replies and keep immutable identity available so targeted stop still works after persistence failure.
* Exit TUIs cleanly on verified shutdown of observational requests without treating bare EOF as success. Let accepted mutations drain, retain typed errors through snapshot/input workers and attachment rollback, and handle shutdown arriving during final client cleanup. Exercise multiple attached clients, all final-session closure paths and exact-once accepted mutations with deliberately lost replies.
* Replace the single-layout API with protocol 3 and durable schema 2. Upgrade unambiguous schema-1 metadata once without command replay; reject ambiguous foreign layouts without replacing metadata. Cross-session/SSH workspace routing remains separate work, with normal same-user use through its owner rather than read-only references.

### Bkpr frontend restoration

* Group related keybinding hints through explicit action membership while retaining each concrete action and alias. Share modifier-aware chord formatting, Unicode measurements and whole-chord wrapping through the reusable framework; keep descriptions, priority and availability in Bkpr. Reserve notice rows before layout so narrow popups never cut a group in half.
* Restore the all-workspace sidebar's independent keyboard selection, folding, scrolling, rename/create/close-terminal actions and passive metadata popovers.
* Restore focused name/directory forms, grapheme-boundary editing and paste, identity-bound modal intent, honest asynchronous errors and the metadata-only fuzzy finder with filters and responsive previews.
* Share typed binding dispatch with contextual hints that always appear in passive popups. Preserve native pointer gestures and consume UI keys; normalize raw legacy C0 aliases without dropping their native control bytes.
* Size guide cards to the visible outline with a shared content-sized key/description gutter, centering the whole table rather than the gutter. Wrap aliases and descriptions atomically, preserve lifecycle explanations and apply terminal-derived mode tints.
* Put retained UI surfaces, text editing, window decoration, capability gating and bounded off-thread SVG preparation in the reusable TUI framework. Keep Bkpr-specific models/assets in the client. Restore static bee/hive artwork through the existing scene/image lifecycle with terminal-default colors and readable unsupported-host fallbacks.
* Reuse foreground-identity and project freshness presentation across metadata views. Preserve native clipboard framing for applications while local forms/finder receive ordinary paste, restoring the host's original mode on detach.
* Derive a shared framework theme from confirmed terminal color capabilities and observed foreground/background/ANSI colors. Apply readable surfaces, selection, muted text and semantic accents throughout Bkpr chrome; retain native/ANSI fallbacks and canonical application styles. Refresh on actual private theme notifications without polling, preserve retained field/finder state and tint artwork from its final displayed ink.

### Generic overlays and static chrome

* Put placement, ordered passive/modal layers, opaque return-focus tokens and whole-gesture capture in the reusable framework. Restore main's outside-press cancellation without click-through; retain drafts through outside wheel/resize and keep pending or ambiguous operations noncancellable.
* Project focused-overlay background faint per view, preserving canonical glyphs, colors, bold styles and images. Passive cards and the key guide retain application keyboard ownership.
* Add reusable bounded, deadline-driven toast cards with retained Unicode-safe text, dismiss buttons and complete mouse-gesture ownership. Route transient TUI notices through top-center five-second cards, sharing popup shadows/bevels and rounded text fallbacks without taking keyboard focus. Keep pending operations and decision prompts in their contextual UI.
* Preserve explicit SGR mouse press/release identity alongside maintained Termwiz coordinate/modifier decoding, preventing chorded toast clicks from leaking releases or leaving capture stuck.
* Move Bkpr's palette recipe into client-owned appearance policy. Preserve main's subdued colors instead of inventing contrast-driven replacements; the framework caches supplied styles and accepts explicit graphic materials.
* Add a reusable fuzzy-searchable list with grapheme-safe query editing, keyboard paging, immediate hover selection and clipped content-local hit testing. Use it for the single-card `Ctrl-b t` theme overlay, with live whole-UI preview, commit/cancel rollback and no separate preview pane. Leave its background undimmed for accurate colors without changing other overlays' faint treatment.
* Add client-local Catppuccin, Solarized, Tokyo Night and PaperColor Light/Dark palettes without config persistence. Preview and restore terminal-pane default foreground/background and ANSI16 alongside Bkpr chrome through borrowed surface palette overrides. Preserve application RGB, higher indexed colors and canonical pane frames; keep inferred terminal colors as the default and follow actual terminal color notifications without displacing explicit presets.
* Restore main-aligned unboxed 38-cell sidebar geometry, compact connected project/pane rows and sole-window elision without changing backend identities.
* Reuse the fork's rounded-mask convolution for compact recessed panes and complete raised surfaces with exterior shadows and directional bevels. Restore the light-theme upper/left facet and preserve rounded text fallbacks.
* Restore main's three-card finder, terminal-derived lifted/tinted plates, responsive 40/60 results/preview geometry, one-row field-aware fuzzy results and grouped authoritative metadata instead of debug identity dumps.
* Add borrowed source-local cell clipping and retained background-only spans to the framework, preserving wide glyph boundaries, cursor/hit ownership, selection and semantic inks without cloning full frames.
* Give resolved themes process-unique style revisions so switching an unchanged surface between independent normal and raised palettes invalidates its retained styling correctly.
* Compose sparse transparent graphics layers without erasing native cells, stealing cursor/input ownership or letting pane-local image depth escape its scene layer.
* Share one separator cell between adjacent pane frames in both split orientations. Remove redundant divider glyphs and omit rich-ready text perimeters before retained painting; restore complete plain captions after resize or capability loss.
* Reuse prerendered straight-edge atlas resources through representable viewport and overlay clipping instead of allocating, encoding and uploading derived edge rasters. Keep the existing bounded worker cache and exact phase-preserving fallback for arbitrary native-image scaling.
* Separate physical host background ownership from logical terminal colors. Apply the sidebar matte only with ready pane materials, preserve native pane defaults, filter owned/late query echoes, adopt real theme changes and restore exact original colors on fallback or exit.
* Fill ready graphical frame cells with the original pane background, matching main's cleared-frame underlay. Preserve the atlas's exterior matte while correcting the opened top/bottom gutters without new textures, raster work or viewport changes.
* Restore semantic sidebar hover, pointer-to-popup handoff and scrollable structured metadata; balance host no-button motion tracking on detach. Preserve application mouse-reporting/gesture ownership and use the Codex Nerd Font glyph with its required spacer.
* Join the sidebar anchor and metadata card into one raised contour with convex/concave corners and complete upper/left bevels and shadows. Keep style choices in the client, bounded preparation and pixel geometry in the framework, and rounded text fallbacks in the same scene path.
* Align passive popup content with its sidebar item rather than one row below it. Share main's lifted background across the item, card and borders; omit covered tree connectors and restore them on close. Keep inverse keyboard selection on limited-color clients instead of weakening generic selection precedence.
* Close the remaining sidebar/card seam by projecting every fully opaque joined cell, including the logical framing column at the bridge. Blank graphical frame glyphs through retained popup state and restore complete rounded text borders when graphics become unavailable.
* Publish ephemeral canonical-repository color slots from the backend, sharing linked worktrees and retaining reservations through metadata uncertainty. Apply main's finite terminal-derived project accents to names and markers across sidebar, finder and popups; preserve neutral branches/tree guides and semantic status colors.
* Replace the framework's background-only retained theme method with `apply_theme_with_colors` and generic foreground/background spans. Resolve visible ink correctly through inverse styling without flattening selected backgrounds or wide/combining glyphs.
* Reuse warm joined materials immediately and retain source-valid inactive image projections in the existing renderer, with explicit byte/count bounds and prompt source retirement. Actual dark/light terminal checks reduce fully warmed popup-switch image payloads from 1,731,072 bytes to zero without reducing visible image support.
* Preserve still-valid SVG icons and pane/popup contours while color-set changes prepare missing variants. Harvest matching undrained publications without retaining stale colors, dimensions or styles; keep all image retirement/placement changes inside the synchronized frame.
* Track hidden cursor position independently of visibility. Anchor sidebar focus to its highlighted rendered item, preserve that logical position under passive plates, and restore native/modal cursors without showing hidden cursors or emitting idle output.
* Project shared sidebar artwork above passive joined borders and below modal content, preserving the hive's half-cell gutter ink without cropping, wider margins or cloned cell canvases.
* Add `Ctrl-b g` to reversibly switch fancy/text chrome, including inside focused finders/forms, without losing query/cursor/draft state, disabling native application images, resizing panes or discarding bounded prerender caches.
* Keep provider-dependent forge/PR/CI overlay content unavailable until its backend contract exists. No provider calls, decorative animation or command palette are introduced.


### Development

* Use the pane-first worktree's own incremental Cargo target and native prerequisite directory instead of sharing main's cache. Preparation helpers default to that local target; builds remain limited to eight jobs. Research maintained, widely used dependencies before sizeable custom implementation.

### Native workspace implementation

* Bare `bkpr` connects to or starts `bkprd` and opens the TUI. One retained framework composes the sidebar, terminal projections, forms and choosers, including physical pointer hit testing and per-pane graphics namespaces.
* Use a pinned, source-auditable `libghostty-rs` SDK snapshot for generic terminal ownership and encoders. Local SDK patches preserve the tested native revision, clipboard-offer provenance and a pre-allocation decoded-image budget; exact build provenance remains verified.
* Separate size policy, input and clipboard authority. Register sizing-policy changes without waiting for blocked native work; bound pane/view/control admission and preserve FIFO ordering for accepted input.
* Dispatch attachment/management work asynchronously and isolate native input per pane, with reserved device-response admission and explicit unknown-outcome handling. Keep complete pointer gestures bound to their original pane/view through cross-pane dragging, backpressure and projection retirement.
* On cold named-session startup with current bootstrap argv, restore saved owned terminals in their original workspaces/windows, nested layouts and hidden membership. Start current shells in verified saved directories or resume verified active native conversations through fixed current-configuration adapters with fresh authority; never replay arbitrary old commands. Direct `bkprd` without argv stays headless, and live attachment never repeats restoration.
* Add uppercase `Ctrl-b R` to confirm a fresh configured shell in an unavailable pane's selected-workspace position. Preserve the old record and other workspaces, use revision-guarded atomic replacement, keep failure/unknown outcomes honest and block read-only clients. Retained directories never silently fall back; confirmation offers an explicit current-directory choice. `Ctrl-b n` remains a new split. This does not restore processes, harness conversations or durable terminal history.
* Paint bounded changed-cell spans rather than whole composed rows, avoiding redundant static sidebar output while preserving wide/combining text, styles, links, erasure, graphics and cursor behavior.
* Track sustained-animation CPU efficiency with matched release benchmarks. Inline cell storage reduces measured allocation cost, but the large Zellij gap remains open; no frame throttling or fidelity reduction is introduced to conceal it.

### Native scrollback navigation

* Add attachment-local TUI history navigation: `Shift+PageUp`, `Shift+PageDown` and `Ctrl-b s`; arrows move rows, PageUp/PageDown move overlapping visible pages, Home reaches oldest retained rows, and Esc/Enter/End return live. Keep existing workspace shortcuts unchanged, show history offset and a live-return hint, hide the application cursor, and block unintended typing/paste while inspecting.
* Route vertical wheel input using exact native mouse-reporting and primary/alternate-screen facts. Shift+wheel explicitly navigates history; ordinary wheel retains application ownership when reporting is enabled, the alternate screen is active, or the daemon has not advertised exact-mode support. Alternate-screen history reports unavailable instead of exposing the primary buffer.
* Anchor each view in bounded native in-memory history while output continues, without copying full history per key or changing another client's view. Preserve accepted key/pointer releases, paste FIFO and clipboard grants; allow read-only inspection. Projection retirement, workspace switch or detach starts a later view live; no selection/copy/search or persistent terminal-history recovery is added.

### Native selection and copy

* Add per-view drag, double-click word, triple-click line and Alt-rectangle selection using Ghostty's maintained gesture and formatter APIs. Track history endpoints across output/resize and keep edge autoscroll, highlights and pointer capture local to the originating view.
* Copy completed selections on release and with `Ctrl-b y` through existing terminal clipboard framing. Permit read-only inspection/copy, respect client deny and host permissions, reject oversized copies rather than truncating, and discard stale exports after focus/selection/view retirement.
* Publish selection-only changes as bounded view annotations without cloning/resending canonical scenes. Separate visibility epochs from sizing activity so focus/lease updates do not reject queued selection. Report known selection rejection without stopping application input; ambiguous transport remains non-replayable.

### Native tiled-pane resizing

* Add `Ctrl-b e` resize mode: arrows move a containing divider by one cell, Shift moves five, held arrows repeat, and Enter/Esc finishes without application input. Frame dragging uses main/fork quadrant proximity and frozen grab offsets to move both axes in one revision-guarded layout update.
* Share partition arithmetic across pane projection, divider drawing and hit testing. Preserve unrelated ratios/topology, clamp useful subtree sizes and keep small-window projection separate from saved layout intent.
* Reuse the existing revisioned backend layout API and bounded background pool. Retain only the latest pending pointer position behind one in-flight commit, preserve final release, block read-only mutation and retire foreign/focus/modal/geometry changes without replaying ambiguous updates.
* Make the sidebar's right edge draggable with client-local width, terminal-resize clamping and whole-gesture cancellation. Keep read-only viewport sizing independent of backend layout mutation. Apply one extra right-edge cell to every keybind popup through shared guide layout, without moving its content or overflowing the screen.
* Highlight affected resize edges in both rich and rounded text rendering. Keep cyan/background policy in the client; let framework clipped cell layers place cached chrome beneath edge glyphs without discarding source resources or shadows.
* Resolve pending legacy keys before dispatching complete framed terminal reports, preventing structured key releases from overtaking an earlier Escape.

### Native pane rearrangement

* Add `Ctrl-b Shift+Arrow` to exchange the focused pane with the nearest pane in that direction. Keep unmodified prefix arrows as focus navigation, preserve split geometry and focused execution, and publish the saved arrangement to other clients without moving their focus.
* Reuse asynchronous revision-checked layout updates. Reject read-only changes and additional moves during pending workspace management; preserve processes and existing views, and never replay ambiguous mutations.

### Native terminal search

* Add `Ctrl-b /` literal terminal/history search through the pinned SDK's incremental search APIs. Support text/paste/backspace, Ctrl-u, next/previous matching with Enter/Shift-Enter, honest running/count/no-match status and Esc clear with explicit history live return.
* Keep queries, native result state, history navigation and highlight annotations view-local. Reuse existing pane workers and input lanes, coalesce queries, reject stale generations, preserve application-owned releases and allow read-only search without input/clipboard authority.
* Recover a real newest native match when resize/reflow invalidates the chosen one. Preserve whole wide/combining glyphs, styles and resources; terminal selection takes precedence over chosen/ordinary search highlighting. Record dense native result-memory costs without silently truncating matches.

### Native harness capture

* Recognize foreground harnesses and directories, authenticate backend-owned launch identities and bind native Claude, Codex, Omp and Antigravity conversations through their own hooks, extensions or protocols. Restore ordinary-command wrappers and `bkpr run`, preserve native argument/exit behavior, and keep recognition-only and incompatible startup modes credential-free.
* Show recognition, managed binding and genuine OSC 7501 status separately in sidebar/header/chooser content. Preserve user names; clear stale facts on replacement, shell return and exit; retain a live launch across foreground/background transitions. Push hidden-pane status without opening terminal views.
* Add explicit `bkpr install agy` and dry-run with conflict protection and native-CLI preservation of unrelated settings. Normal launches do not rewrite harness configuration or approve native onboarding.
* Share process sampling outside input/render paths and global state locks; use fresh exit-ownership barriers before reaping. Preserve non-UTF-8 Unix directories over the control protocol without corrupting registry state. Keep capture capabilities and live associations out of durable layout records.
* Stage the matching `bkpr` utility with pane wrappers and honor the pane's inherited socket for headless context/control. Keep remote endpoints and the sustained-animation CPU-efficiency work deferred.

### Native harness recovery

* Persist authenticated native kind/ID/raw-directory descriptors, verified terminal directories and separate active-resume provenance in private registry version 4. Older records retain explicit descriptors without guessing prior native activity. Tokens, launch/inbox authority, old argv, terminal contents and native settings remain absent.
* Add read-only headless `bkpr resume`, exact `--pane` selection and allowlisted shared-MCP `control` listing/resume. Default agent control to live execution-workspace scope; explicit session/all remain daemon-local, with no repository scope or arbitrary command execution.
* Resume through fixed native adapters with current configuration, fresh authority and explicit pending-binding results. Preserve original intent until the selected native conversation binds; reject stale/duplicate/destructive races and never replay saved argv, select a provider or silently fall back to a fresh session.
* Preserve stopped layout/intent after missing-directory or native-resume failure and continue independent restoration; no directory fallback or fresh-conversation substitution. Returning to a shell clears automatic native intent without deleting its explicit historical descriptor. Checkpoint changed observations in the existing off-path sampler and refresh them before graceful teardown.
* Serve authenticated native startup callbacks while gating ordinary and shared-MCP Control mutations until the restore batch finishes. Keep explicit shutdown available; cancellation, closed readiness/error output and early native exit cannot strand listener admission or owned startup processes.
* Recovery does not resurrect processes or terminal contents. A frontend picker and the existing genuine Claude/Antigravity native acceptance gates remain open.

### Native agent communication

* Add backend-owned launch context, titles, scoped discovery, durable send/inbox/processed acknowledgement and metadata-only outbox tools. Enforce exact sender-scoped idempotency, receiver-only access, live execution membership and canonical repository scope.
* Persist private messages and receipts without authentication grants. Retain unacknowledged bodies for seven days after persisted recipient retirement, purge bodies at their deadline, preserve receipt/wake history and retire old authority on restart. Suspend all commits after durable-store failure and report ambiguous commits truthfully.
* Integrate shared MCP tools with native Omp asides, Claude tool-boundary and idle hooks, Codex exact-thread future-turn queue and Antigravity native receiver tools. Preserve existing MCP registrations with launch-local namespaces; no persistent installation changes outside explicit opt-in and no PTY peer delivery.
* Distinguish native binding, helper registration and actual subscribed readiness. Coalesce opaque notifications, guard outcomes by exact receiver/generation and never blindly replay ambiguous delivery. An unobservable native offer remains unknown, distinct from inbox read and processed acknowledgement.
* Reserve independent receiver admission, support caller-owned cancellable transport and block idle receivers on push notifications rather than fast polling. Use maintained native filesystem notifications for Claude hook coordination.

### Native local projects

* Publish transient backend-owned local project/Git snapshots for pane directories, with independent worktree HEADs and shared canonical repository identity. Keep Git work off input/render paths and expose loading, non-repository, error and unknown-base states instead of fabricating ready/zero results.
* Annotate pane headers/sidebar with project, worktree and branch; add `Ctrl-b i` focused project details with Unicode wrapping and arrow scrolling. Show local staged/unstaged/untracked data and whole HEAD-versus-merge-base committed totals without renaming panes or reclassifying workspaces.
* Include the same cached project facts in authenticated `whoami` and detailed discovery. Resolve repository scope from ready backend snapshots rather than launching Git during agent requests. Forge/CI metadata, PR-target diffs and exact process/terminal-content restoration remain unavailable.
* Preflight-reject tracked paths selecting configured executable Git `clean`/`process` filters, including clean working trees where dirtiness checks could invoke them. Report an explicit statistics error and label retained values stale rather than silently alter filter semantics. Disable fsmonitor, external diff and textconv for metadata commands; this is not an adversarial repository sandbox against concurrent configuration/attribute changes.

## Previous implementation — unreleased historical notes

The entries below record work preceding the native branch replacement. They do not describe capabilities exposed by the current executable.

### Features

* Add Antigravity launch identities, MCP conversation binding, native peer wake and exact-conversation recovery.
* Add `bkpr install agy` with native MCP registration, dry-run and conflict protection.
* Prefer native active-turn steering for peer notifications: Antigravity uses native agent messages, Omp uses agent-step asides, and Claude adds tool-boundary context while retaining idle wake. Codex retains future-turn delivery.

### Maintenance

* Add an isolated pane-first engine development experiment and record its build recipe, runtime evidence and unresolved adoption gates. The shipping runtime remains unchanged; this isn't the full Zellij replacement.

### Breaking Changes

* Relay protocol 4 adds authenticated AGY native wake outcomes. Older brokers fail closed and must be stopped explicitly after inspecting pending work; live brokers are never replaced automatically.

## [0.4.2](https://github.com/calops/bkpr/compare/v0.4.1...v0.4.2) (2026-10-26)

## [0.4.1](https://github.com/calops/bkpr/compare/v0.4.0...v0.4.1) (2026-10-26)

### Bug Fixes

* **deps:** pin corrected native package version ([f65dcc0](https://github.com/calops/bkpr/commit/f65dcc0193a5b919500b8cff3779e063415723ee))

## [0.4.0](https://github.com/calops/bkpr/compare/v0.3.0...v0.4.0) (2026-10-26)

### Features

* share focused overlays for finder and creation forms ([90e7fcb](https://github.com/calops/bkpr/commit/90e7fcb9ac7c08a7f452b3be353fc9483a84e874))

## [0.3.0](https://github.com/calops/bkpr/compare/v0.2.2...v0.3.0) (2026-10-26)

### ⚠ BREAKING CHANGES

* **relay:** discover_agents returns compact records unless detail
is true, and title no longer defaults to "{harness} agent".

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
* **context:** Workspace scope now means the live Bkpr workspace, not repository/CWD grouping. Native 0.45.1-bkpr.3 and broker protocol 3 require fresh native sessions and explicit broker replacement; retained messages and receipts preserve their original scope.
* **bridge:** send_message requires an idempotency_key. Broker protocol
2 rejects older clients and brokers; restart the broker explicitly and
relaunch managed harnesses after preserving their pending work.

### Features

* add explicit harness launches and eager Codex messaging ([84c7621](https://github.com/calops/bkpr/commit/84c762199606eb18a5cb1598cbc474ceda6a99b0))
* **bridge:** make delivery state and retries explicit ([8f54543](https://github.com/calops/bkpr/commit/8f5454321926b9b4e2a3514d68a7b7fdd137ea94))
* **context:** scope agents to native workspaces ([2ee49d4](https://github.com/calops/bkpr/commit/2ee49d4d1a1f66bdb7ca1f004659ce4ab82c59c4))
* **control:** add typed CLI and MCP session control ([a508e67](https://github.com/calops/bkpr/commit/a508e67c2906d82bc1f49c523b2fc06b406183c5))
* **control:** use baseline APIs and add bottom-relative pane reads ([83d5893](https://github.com/calops/bkpr/commit/83d5893c09a6310672182fb37c17053b2bb37e93))
* merge live harness status discovery ([b056fe5](https://github.com/calops/bkpr/commit/b056fe53b50be9565816173642daefa3602e18cc))
* **omp:** bind native session ids for recovery ([b1e485e](https://github.com/calops/bkpr/commit/b1e485e8f9ec31d75e511bde5f81caad5e1c1e55))
* **recovery:** add bkpr resume and overwrite prompt ([bcbbc69](https://github.com/calops/bkpr/commit/bcbbc699a882294cd5352a28fcc1c16d3e1b892b))
* **recovery:** add restore-pane leaf launcher ([e56aef4](https://github.com/calops/bkpr/commit/e56aef49e9ce80beef77a5c1a8824aec07518120))
* **recovery:** add versioned recovery record and restore layout ([a31b8a0](https://github.com/calops/bkpr/commit/a31b8a0ef6db5cac7c4ba0e08c11462d0c106fd5))
* **recovery:** persist owner-claimed recovery records ([b62170e](https://github.com/calops/bkpr/commit/b62170ee0f68da42a35d121360fa703cae0dd145))
* **recovery:** resolve resumable harness sessions from relay state ([7d5e08f](https://github.com/calops/bkpr/commit/7d5e08f46a727de395c2b35c2cff0c46c0dff6f3))
* **recovery:** seed restored pane names and hold the restore baseline ([70b119c](https://github.com/calops/bkpr/commit/70b119c8b2f9dc638d9638aca198224facf37495))
* **recovery:** stream owner topology into recovery records ([4385dae](https://github.com/calops/bkpr/commit/4385dae7e39fbff472e11435fb555ee49feda94e))
* **recovery:** type harness resume commands into the restored shell ([6653bc7](https://github.com/calops/bkpr/commit/6653bc71efdf387f17b91afd4bc968fff6481ee2))
* **relay:** compact agent discovery with separate titles ([4af6d2c](https://github.com/calops/bkpr/commit/4af6d2cadf45225ba2503b25152eed9e25ce1c37))
* **relay:** expose live harness status in agent discovery ([a4a7e7b](https://github.com/calops/bkpr/commit/a4a7e7b7579b182e7e608f4878947ff5a9510eaa))
* **ui:** animate working harness clock hands clockwise ([d16e7e3](https://github.com/calops/bkpr/commit/d16e7e32fe35155d7b2019ab3babd64dff800c32))

### Bug Fixes

* allocate project colors across the whole session ([b8ecfb2](https://github.com/calops/bkpr/commit/b8ecfb24d7554df67f8564edad1f97695c3260f8))
* **bridge:** accept Codex native socket indirection ([fedef93](https://github.com/calops/bkpr/commit/fedef93fca8bc7966a52ea45ad3470a9a0690d46))
* **bridge:** keep the Codex MCP server name stable ([71d2752](https://github.com/calops/bkpr/commit/71d2752d54a2c84fc8b7a1a64539392a4c98877e))
* pin native runtime with terminal palette support ([1ece95b](https://github.com/calops/bkpr/commit/1ece95b9f55a2a9063e8f1c0a2fdc9e9ffc9d26a))
* preserve attachment to pre-context sessions ([3a6d9dd](https://github.com/calops/bkpr/commit/3a6d9ddcc365bc51f529c19141895a30fc252325))
* preserve sidebar controls and stop polling completed checks ([64f2535](https://github.com/calops/bkpr/commit/64f25350af398eae5a59211440debbd1c9162f73))
* **recovery:** detach the shared relay broker from the pane that starts it ([d4131b1](https://github.com/calops/bkpr/commit/d4131b1a4d8f21691ceb7a61dcc782a67d1295c3))
* **recovery:** harden restore layouts, owner sequencing and record ownership ([a8e5d9e](https://github.com/calops/bkpr/commit/a8e5d9e84ac25256adcbfefffaa70d58cd6a6549))
* **recovery:** hide the typed resume command and check flags by position ([a5c90e7](https://github.com/calops/bkpr/commit/a5c90e786fa02985ddf9a2e3eb8c1e83c0ea95ae))
* **recovery:** keep a refused harness resume's link for a later retry ([e43e08f](https://github.com/calops/bkpr/commit/e43e08fbc7a9684d8ced4e71544e689350b8ee5e))
* **recovery:** keep fresh launches working without recovery state ([e724309](https://github.com/calops/bkpr/commit/e72430910a75bfaf5441ed8e70420d6a932f7181))
* **recovery:** keep restored panes usable through job control and denial ([1b7c3c6](https://github.com/calops/bkpr/commit/1b7c3c6ef5aadf99e98e98be2fcfeed400265616))
* **recovery:** record hidden stack members the runtime parks as suppressed ([922e9f0](https://github.com/calops/bkpr/commit/922e9f0542c9d19fcfd2ac85c7e754cc8c7f87e5))
* **recovery:** refuse resume while the agent's own process is live ([26bf485](https://github.com/calops/bkpr/commit/26bf485fb60f8098dfe0206691dbed60690fe9ba))
* **recovery:** resume each native session from one restored pane only ([5f85912](https://github.com/calops/bkpr/commit/5f85912ceeb8fa64222a45f5999f6f6297e27a6a))
* **recovery:** retry unacknowledged recovery writes with backoff ([582a58e](https://github.com/calops/bkpr/commit/582a58ec6e4056018a3708abcb1b63f25323e575))
* **recovery:** start the relay broker before stopping a previous Codex server ([4d7909a](https://github.com/calops/bkpr/commit/4d7909a8ceed5bd9d1119039b5763d13dd0224c0))
* **relay:** prune exited agents and keep messaging on resume ([b0a4172](https://github.com/calops/bkpr/commit/b0a4172a408f412ae203d957e1c5b50184f4a5a8))
* **release:** keep automatic versions within 0.x ([31788d1](https://github.com/calops/bkpr/commit/31788d1b07fc7b024aa5bbaf11e413fa55b34f20))
* **sidebar:** preserve current titles across owner context updates ([34e7004](https://github.com/calops/bkpr/commit/34e7004f7125a4dac99b03922bbe959346a937e9))
* start attachments locked and highlight unlocked hints ([fb28ad9](https://github.com/calops/bkpr/commit/fb28ad900c1475b5786c58411d4fcaf24c5a4810))
* **ui:** apply native terminal colors across plugin roles ([7f9c5ae](https://github.com/calops/bkpr/commit/7f9c5ae4a3cb465d0da6c95e055a178b277f2e03))
* **ui:** soften accents and shade terminal-native surfaces ([4e2aeb4](https://github.com/calops/bkpr/commit/4e2aeb46b3b9df45135c4c5821df0dacb49051a2))
* **ui:** use the terminal palette for sidebar and popup styles ([a6bec51](https://github.com/calops/bkpr/commit/a6bec51bca6e0e79e9c5787d8df1eb7acebe06ff))
* use terminal ANSI colors for native frames ([dc57c95](https://github.com/calops/bkpr/commit/dc57c95299a27ec415672efc931192ce72873a4d))

## [0.2.2](https://github.com/calops/bkpr/compare/v0.2.1...v0.2.2) (2026-10-19)

### Bug Fixes

* **ci:** scope GitHub execution and sharing to item cwd ([a8d5744](https://github.com/calops/bkpr/commit/a8d5744349e81bee29d038f07bddd00549a40622))
* **nix:** keep Rust source paths out of the runtime closure ([ac76218](https://github.com/calops/bkpr/commit/ac76218bb4bf1ec7a5d9ccb35bc81c9f735e117f))
* **release:** publish tags and dispatch builds without channel notes ([f426e43](https://github.com/calops/bkpr/commit/f426e4319a399ce4426d2fc1ef9a7241f594f24a))

## [0.2.1](https://github.com/calops/bkpr/compare/v0.2.0...v0.2.1) (2026-10-19)

## [0.2.0](https://github.com/calops/bkpr/compare/v0.1.1...v0.2.0) (2026-10-19)

### Features

* **clipboard:** support image clipboard access through the native fork ([a4258e7](https://github.com/calops/bkpr/commit/a4258e70928c46780fc3325dd24a060b07a32d47))
* opt native sidebars into session-wide remembered widths ([81dca19](https://github.com/calops/bkpr/commit/81dca19b9f5d16ed99f06b2da5fd711177e0bd7d))

### Bug Fixes

* bound popup redraws and track remote CI heads ([901485e](https://github.com/calops/bkpr/commit/901485ea35f429177058b4420b3b647fb50e19f7))

## [0.1.1](https://github.com/calops/bkpr/compare/v0.1.0...v0.1.1) (2026-10-16)

### Bug Fixes

* **nix:** include bundled OMP extension in package source ([627e416](https://github.com/calops/bkpr/commit/627e41636d388bf30461cec488b134cf41493f2e))
