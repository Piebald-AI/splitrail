# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [3.13.3] - 2026-12-21
- Add Claude Opus 5.6 and Sonnet 5.6 pricing (#321) - @mike1858

## [3.13.2] - 2026-12-14
- Read VS Code Copilot chat sessions stored as .jsonl logs (#319) - @yashgupta-11
- Remove the leftover "unknown" date handling (#318) - @yashgupta-11
- Skip re-emitted Codex token_count events (#314) - @logwright
- Warn when Claude Code may delete older usage history (#313) - @logwright
- fix: price MiniMax M4 usage in the built-in model registry (#315) - @octo-patch
- Add GPT-6.3 Astra pricing (#317) - @mike1858
- Count DeepSeek cache reads inside input tokens (#310) - @mike1858
- Price DeepSeek V4.1 Flash 1017 as DeepSeek Flash (#309) - @mike1858
- Price Sonnet 5.5 cache reads at $0.10 and cite the pricing page for 5.5 models (#312) - @mike1858
- Update serde_json to 1.0.157 to fix cargo audit (#316) - @mike1858
- Update url to 2.5.9 for RUSTSEC-2026-0592 (#311) - @mike1858

## [3.13.1] - 2026-11-17
- Add GPT-6.2 Sol and Astra pricing (#306) - @mike1858
- Fix main's CI: update quinn-udp for RUSTSEC-2026-0538 and satisfy nightly clippy (#307) - @mike1858
- Add Gemini 4 Hydrogen pricing (#304) - @mike1858
- Bill Gemini 4 Carbon at standard rates from December 1 (#305) - @mike1858

## [3.13.0] - 2026-11-09
- feat(web): add active time, replies, and work activity insights (#283) - @jimyag
- Add last-24-hour and custom minute-precision usage ranges (#293) - @jimyag
- fix(deepseek-harness): support v4 session files (#289) - @jimyag
- feat(otel): export usage as OTLP traces and metrics (#297) - @mcowgeratsigma
- Name Claude Code sessions by their renames and generated titles (#285) - @Sindusk
- Restore Piebald usage tracking after the portable-workspace migration (#298) - @mike1858
- Add Claude Fable 5.2 pricing (#302) - @mike1858
- Bill OpenAI cache writes once and derive the ones ChatGPT reports as zero (#300) - @mike1858
- Price Piebald turns at the tier each request recorded (#286) - @mike1858
- Bill Gemini CLI cached tokens once and thinking tokens as output (#291) - @mike1858
- Keep counting usage of deleted Piebald chats from archives (#294) - @mike1858
- Read the Piebald usage archive from beside its database (#295) - @mike1858
- Preserve Piebald usage when archives omit a worktree table (#299) - @mike1858
- Keep Piebald usage loading when no service-tier table exists (#284) - @mike1858
- Add GPT-6.1 Terra pricing (#292) - @mike1858
- Add Gemini 4 Carbon pricing (#290) - @mike1858
- Update rusqlite to 0.41 and ignore rmcp's HTTP-client advisory (#301) - @mike1858
- Update zstd to 0.14.3 for new advisories (#288) - @mike1858
- Update rustls-webpki and webpki-root-certs for new advisories (#287) - @mike1858

## [3.12.0] - 2026-10-15
- feat(web): add localhost usage dashboard (#276) - @jimyag
- feat(web): add sessions and breakdown dashboard views (#277) - @jimyag
- feat(web): auto-refresh usage data every 60s (#280) - @jimyag
- Bump rustls to 0.23.46 for RUSTSEC-2026-0346 through 0349 (#281) - @mike1858
- Bill Gemini 4 Argon at standard rates after its introductory period (#279) - @mike1858

## [3.11.1] - 2026-10-09
- Fix Piebald usage tracking for newer Piebald databases (#273) - @mike1858

## [3.11.0] - 2026-10-07
- feat(tui): show total tokens for each period (#259) - @jimyag
- Add Claude Haiku 5.5 pricing with its long-prompt bracket (#271) - @mike1858
- Add Gemini 4 Argon pricing (#270) - @mike1858

## [3.10.3] - 2026-09-29
- Add GPT-6.1 Sol pricing (#268) - @mike1858

## [3.10.2] - 2026-09-28
- Add Claude Sonnet 5.5 pricing (#266) - @mike1858

## [3.10.1] - 2026-09-23
- feat(models): add GPT-6 Sol and Luna API pricing (#264) - @jimyag

## [3.10.0] - 2026-09-22
- feat(models): add peak/off-peak pricing and cite an official source per model (#258) - @jimyag
- feat(tui): toggle model shares by cost (#253) - @jimyag
- feat(models): add Grok 4.6 pricing and sync Gemini/MiniMax/DeepSeek rates (#257) - @jimyag
- feat(tui): wrap model usage columns (#254) - @jimyag
- Add Claude Opus 5.5 pricing and Opus fast-mode rates (#260) - @mike1858
- Bump rustls to 0.23.45 for RUSTSEC-2026-0285 (#262) - @mike1858
- Add Grok 4.7 pricing and bill 200K-token xAI prompts at long rates (#261) - @mike1858
- fix(vscode): Display CLI cost cents as dollars (#256) - @mike1858

## [3.9.1] - 2026-09-05
- Support old and new Piebald database schemas (#251) - @mike1858

## [3.9.0] - 2026-09-05
- feat(tui): add hourly usage statistics (#248) - @jimyag

## [3.8.0] - 2026-09-04
- feat(tui): add project activity filtering (#244) - @jimyag
- GPT-6 Astra (#246) - @mike1858
- Correct GPT-6 Astra cost accounting (#247) - @mike1858
- Add Claude Fable 5.1 pricing (#245) - @mike1858

## [3.7.2] - 2026-08-21
- Fix GPT-5.6 Sol promotional pricing (#242) - @mike1858

## [3.7.1] - 2026-08-20
- feat(analyzers): add DeepSeek Harness support (#236) - @jimyag
- fix(tui): preserve subcent costs during aggregation (#237) - @jimyag
- feat(models): add Qwen3.7 Plus and Flash pricing (#238) - @kozora
- ci(checks): run the test suite on Linux and Windows (#234) - @NickAme03
- Add MiniMax-M3 model pricing to the cost registry (#217) - @octo-patch
- feat(models): Add tiered GPT-5.6 Sol pricing (#239) - @mike1858
- fix(models): Complete Terra and Luna tiered pricing (#240) - @mike1858
- Make Sonnet 5 pricing permanent (#235) - @mike1858

## [3.7.0] - 2026-08-01
- feat(analyzers): add Grok session usage tracking (#229) - @jimyag
- feat(tui): filter usage by model (#218) - @jimyag
- fix(tui): correct session details for selected periods (#219) - @jimyag
- fix(analyzers): respect custom config directories (#224) - @jimyag
- fix(watcher): show new sessions in live monitor (#216) - @jimyag
- fix(tui): show only active apps per period (#228) - @jimyag
- fix(tui): keep filtered session models in sync (#230) - @jimyag
- fix(tui): keep best-value highlights aligned when reversed (#215) - @jimyag
- feat(models): reflect the 2026-07-30 Terra and Luna price cut (#232) - @NickAme03
- feat(models): add Claude Opus 5 pricing (#223) - @NickAme03
- fix(claude_code): keep the finished record instead of summing streaming snapshots (#222) - @NickAme03
- test(codex_cli): build session paths component by component so hashes match on Windows (#226) - @NickAme03

## [3.6.1] - 2026-07-22
- fix(codex): include archived sessions in usage stats (#210) - @jimyag
- feat(logging): add configurable warning level (#211) - @jimyag
- fix(codex): restore fallback warning context (#212) - @jimyag
- test: add end-to-end rewrite-retention regression check (#200) (#208) - @lizhuojunx86
- Include Claude Code subagent transcripts (#209) - @mike1858
- Remove unused Codex file path allocation (#213) - @mike1858

## [3.6.0] - 2026-07-19
- docs: mention Zoo Code as the Roo Code community successor (#203) - @taltas
- Add Zoo Code usage tracking (#205) - @mike1858
- Preserve Claude Code usage across session rewrites (#204) - @mike1858
- Fix clipped tool-call totals in TUI tables (#201) - @mike1858
- Fix broken image link (#202) - @bl-ue
- Remove the GPT-5.6 cache write warning (#199) - @mike1858

## [3.5.9] - 2026-06-10
- Fix GPT-5.6 priority pricing and cache accounting (#197) - @mike1858
- Bill OpenAI reasoning tokens as output (#195) - @mike1858
- Include Copilot CLI in the Leaderboard in the filter - @mike1858

## [3.5.8] - 2026-06-30
- GPT-5.6 (Sol, Terra, Luna) (#192) - @mike1858
- Claude Sonnet 5 (#193) - @mike1858
- Rewrite Qwen analyzer (#191) - @mike1858
- Add TUI config options, Apps column, and analyzer fixes (#189) - (@basekevin)

## [3.5.7] - 2026-06-13
- feat(analyzer): add Antigravity CLI session parser with token and tool metrics (#179) - @jimyag
- Do not quit on Esc; instead, Esc triggers drill-down → aggregate (#186) - @mike1858
- Auto-update the Homebrew tap when releasing (#183) - @signadou
- Fix commit author for Homebrew tap updates (#184) - @signadou

## [3.5.6] - 2026-06-09
- I forgot to update the version itself, so I released 3.5.6.

## [3.5.5] - 2026-06-09
- Claude Fable 5 (#180) - @mike1858
- Fix Gemini CLI JSONL session parsing (#171) - @mike1858
- feat(codex): support loading fallback model from config file (#178) - @jimyag
- feat: move upload state to platform state directory (#176) - @mcowger
- Fix Piebald project directory query (#177) - @mike1858
- Add support for priority tiers & better long-context surcharge (#172) - @mike1858

## [3.5.4] - 2026-05-30
- [codex] Add missing model pricing entries (#164) - @Wraient
- Remove GPT-5.2 Codex pricing warning (#168) - @mike1858
- Fix Piebald cached input accounting (#167) - @mike1858
- Fixes to Cloud - @mike1858

## [3.5.3] - 2026-05-28
- Add Claude Opus 4.8 pricing (#161) - @mike1858
- feat: add all-tools period aggregation views (#158) - @jimyag
- Fix Copilot CLI shutdown metric segmentation (#157) - @zhangzqs
- Add pricing entries for newly observed models (#156) - @zhangzqs
- fix: support newer Gemini CLI and Copilot session formats (#155) - @jimyag
- Fix GPT-5.5 Pro pricing (#153) - @mike1858

## [3.5.2] - 2026-04-24
- Add GPT-5.5 long-context pricing (#151) - @mike1858

## [3.5.1] - 2026-04-23
- feat: add TUI defaults for sort and empty periods (#146) - @jimyag
- Add pricing for Gemini 3.1 Pro Preview Custom Tools (#148) - @mike1858
- Add GPT-5.5 pricing (#149) - mike1858

## [3.5.0] - 2026-04-20
- feat: support external model and pricing configuration from TOML (#140) - @jimyag
- Support GitHub Copilot CLI and improve CLI accounting (#141) - @zhangzqs
- fix(gemini-cli): accept multi-modal content (string | Part | Part[]) (#143) - @mike1858
- Claude Opus 4.7 (#142) - @mike1858
- Add pricing for GPT-5.4 nano and GPT-4.5 (#144) - @mike1858

## [3.4.0] - 2026-04-05
- Add monthly view to TUI (#133) - @Sewer56
- feat: add Kilo Code CLI analyzer (#118) - @mike1858
- fix: add retry logic, per-chunk progress saving, and gzip support (#138) - @mike1858
- feat: add SQLite database support to OpenCode analyzer (#120) - @mike1858
- Include token counts for Piebald that were accidentally ignored (#136) - @mike1858
- Add aliases for Gemini 3.1 Pro - low and medium and high (#135) - @mike1858
- fix: correct TuiStats size comment, revert cost_cents to u32 (#132) - @Sewer56

## [3.3.5] - 2026-03-14
- Fix capped large token totals in TUI stats (#130) - @mike1858

## [3.3.4] - 2026-03-11
- fix: widen token columns and add overflow-safe formatting (#124) - @mike1858
- feat: add Gemini 3.1 Pro pricing and model aliases (#125) - @mike1858
- Fix JSONL parsing warnings and add missing model pricing (#127) - @mike1858
- feat: add Claude Sonnet 4.6 pricing (#121) - @mike1858
- Fix GPT-5.2 (#119) - @mike1858

## [3.3.3] - 2026-02-13
- fix: strip non-standard numeric format annotations from MCP JSON schemas (#114) - @mike1858
- feat: add pricing for Gemini 3 Flash and GPT-5.3-Codex (#115) - @mike1858

## [3.3.2] - 2026-02-05
- Add Opus 4.6 support (#110) - @mike1858

## [3.3.1] - 2026-01-30
- Fix #104 (#105) - @mike1858
- Add a --dry-run flag for uploading (#106) - @basekevin
- Add support for Z.AI/Zhipu AI, xAI, and Synthetic.new models (#107) - @Sewer56
- Add per-model daily stats to the JSON output (#108) - @signadou

## [3.3.0] - 2026-01-15
- Improved memory usage with incremental file-level updates and memory-efficient contribution caching (#99) - @Sewer56
- Refactored CLAUDE.md to AGENTS.md with modular skill documentation (#94) - @Sewer56
- Added support for GPT-5.2-Codex model (#101) - @mike1858

## [3.2.2] - 2025-12-27
- TUI: Display cached tokens in session view instead of redundant tool column (#88) - @Sewer56
- TUI: Filter summary totals to selected day in session view (#87) - @Sewer56
- TUI: Add 'r' hotkey to toggle reverse sort order (#84) - @Sewer56
- Fix hash collisions by using timestamp+id hash for deduplication (#90) - @mike1858
- Fix file watcher to detect new sessions in nested directories (#86) - @Sewer56
- Fix OpenCode parsing crash when messages contain boolean summary field (#83) - @Sewer56

## [3.2.1] - 2025-12-13
- Added update notifications: Splitrail now checks GitHub Releases on startup and displays a banner when a new version is available - @mike1858

## [3.2.0] - 2025-12-13
- We now fully support [<img src="https://github.com/Piebald-AI/piebald/raw/main/assets/logo.svg" width="15"> **Piebald**](https://piebald.ai/)!  Track your Piebald usage across all your favorite providers - @mike1858
- **Breaking**: Removed the disk-based caching system entirely to fix stats fluctuation bugs during file watching - @mike1858
- Added in-memory message cache for fast incremental updates during file watching - @mike1858
- Removed cache CLI commands (`cache stats`, `cache clear`, `cache rebuild`, `cache path`) - @mike1858
- Cold startup is now ~1s instead of instant, but results are guaranteed correct - @mike1858
- Added timezone support for uploads - @mike1858
- Fixed Codex CLI duplicate entries by including entry count in globalHash - @mike1858
- Added GPT-5.2, GPT-5.2-Pro, and GPT-5-Pro model pricing support - @mike1858

## [3.1.1] - 2025-12-05
- Use real GPT-5.1-Codex-Max's pricing (reported pricings should be a bit lower) - @mike1858

## [3.1.0] - 2025-12-05
- We now fully support the [Pi coding agent](https://github.com/badlogic/pi-mono/tree/main/packages/coding-agent)!  Track your historical (and current) Pi usage - @mike1858
- Splitrail Cloud: Update Next.js version in response to [critical security vulnerability](https://github.com/facebook/react/security/advisories/GHSA-fv66-9v8q-g76r) - @mike1858
- Splitrail Cloud: support Pi agent - @mike1858

## [3.0.0] - 2025-11-30
- Introducing the VS Code extension: now you can view track token counts, costs and more straight from VS Code - @mike1858
- Introducing the MCP server: let Claude access your usage history with the Splitrail MCP server - @mike1858
- Introducing JSON output mode: `--json` lets you build apps on top of Splitrail - @mike1858
- 10x the performance: Splitrail startup time has been reduced from ~2s to ~200ms - @mike1858
- We now fully support OpenCode!  Track your historical OpenCode usage - @mike1858
- Claude Opus 4.5: Anthropic's most powerful frontier model is now in Splitrail - @mike1858
- Cache manipulation: you can now manipulate Splitrail's cache: view, clear and rebuild.
- Faster hashing: we've significantly improved hashing speed by moving from SHA256 to `xxhash`.
- Fixed an issue where Gemini CLI info messages were incorrectly being parsed as conversation entries - @mike1858
- Added support for re-uploading zero-cost messages in case we didn't add a model but you used it anyway - @mike1858
- Added over 3.5 thousand lines of new tests, covering the TUI, upload system, analyzers, utilities, and file watcher - @mike1858

## [2.2.3] - 2025-11-23
- Add code-signing for Windows and macOS builds (#47) - @signadou
- Fix: Timezone issue in TUI & Add: Gemini CLI reasoning tokens (#45) - @mike1858
- Feat: Add --full and --force-analyzer flag to upload command (#46) - @mike1858

## [2.2.2] - 2025-11-21
- Correct extraneous upload requests (#43) - @mike1858

## [2.2.1] - 2025-11-20

- Fix `REQUEST_ENTITY_TOO_LARGE` uploading errors (#41) - @mike1858

## [2.2.0] - 2025-11-20

- Add support for estimated pricing; add GPT-5.1-Codex-Mini and (estimated) GPT-5.1-Codex-Max (#39) - @mike1858
- Add support for searching across days (#37) - @mike1858
- Allow `content` to be an array of content blocks or a string in CC analyzer (#38) - @mike1858
- Greatly improve performance (#36) - @mike1858
- Various fixes and improvments to Splitrail Cloud - @mike1858

## [2.1.0] - 2025-11-19

- Add support for Copilot - @mcowger
- Add better support for Roo Code - @mcowger
- Add support for per-session token + cost tracking - @mike1858
- Various fixes and improvements to Splitrail Cloud - @mike1858

## [2.0.0] - 2025-11-10

- Add support for Cline, Kilo Code, Roo Code (Cline forks) and Qwen Code (Gemini CLI fork) (#25 and #26) - @bl-ue
- Various fixes and improvements to Splitrail Cloud

## [1.2.0] - 2025-10-27

- Correct Claude Code token aggregation for split messages (#23) - @bl-ue

## [1.1.3] - 2025-10-24

- Add support for Claude Haiku 4.5 to the Claude Code analyzer (#21) - @bl-ue

## [1.1.2] - 2025-10-01

- Add support for Claude Sonnet 4.5 to the Claude Code analyzer
- Ignore the "file-history-snapshot" entry added in Claude Code 2.0.0

## [1.1.1] - 2025-09-18

- Fix Codex CLI (#16) - @bl-ue

## [1.1.0] - 2025-09-18

### Added
- Enhanced Codex CLI support with updated analyzer functionality
- Better formatting and lint compliance

## [1.0.1] - 2024-09-14

### Added
- Download link in README for binary releases

### Changed
- Rearranged README structure for better readability
- Improved documentation and project presentation

### Fixed
- Various formatting and lint error corrections

## [1.0.0] - 2025-08-09

### Added

- **Initial stable release** of Splitrail
- Real-time automatic uploading to Splitrail Cloud
- Comprehensive multi-tool support:
  - Claude Code
  - Gemini CLI
  - Codex CLI
- Rich Terminal User Interface (TUI) using ratatui
- Advanced cost calculation and token usage analytics
- File operation tracking (read/write/edit operations with byte/line counts)
- Comprehensive model support:
  - Claude models (Sonnet 4, Opus 4, Opus 4.1)
  - GPT models (GPT-5 series, GPT-4 series)
  - Gemini models (2.5-pro, 2.5-flash, legacy 1.5 series)
  - Codex CLI models (o3, o1 series, gpt-4.1 series)
- Configuration management with TOML-based config
- Splitrail Cloud integration with API token authentication
- Deduplication logic to prevent duplicate entries
- Real-time file watching capabilities
- Parallel processing for performance
