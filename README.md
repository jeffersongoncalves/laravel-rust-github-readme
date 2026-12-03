![Laravel Rust GitHub Readme](banners/laravel-rust-github-readme.png)

# Laravel Rust GitHub Readme

[![Release](https://img.shields.io/github/v/release/jeffersongoncalves/laravel-rust-github-readme?style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-github-readme/releases)
[![Tests](https://img.shields.io/github/actions/workflow/status/jeffersongoncalves/laravel-rust-github-readme/tests.yml?branch=main&label=tests&style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-github-readme/actions/workflows/tests.yml)
[![License](https://img.shields.io/github/license/jeffersongoncalves/laravel-rust-github-readme?style=flat-square)](LICENSE.md)

Fetch a GitHub repository's README and render it to HTML in [Laravel for Rust](https://laravel.com/rust):

- conditional (ETag) requests;
- a check window, plus a negative cache for missing READMEs;
- relative images and links rewritten to raw.githubusercontent.com and github.com;
- HTML helpers for external links, lazy images and scrollable tables.

Built on the framework's HTTP client — `laravel::http::client::fake()` works in your tests.

Rust port of [jeffersongoncalves/laravel-github-readme](https://github.com/jeffersongoncalves/laravel-github-readme). The PHP version keeps its cache in a database table plus a disk. This crate keeps it in process memory, so it's lost on restart.

> Laravel for Rust is in beta (0.x). This crate follows it and may break with it until 1.0.

> **The HTML is untrusted** (it comes from a third-party README). Raw HTML and `javascript:` links are dropped while rendering, but sanitize it before display anyway.

## Installation

```toml
[dependencies]
laravel-rust-github-readme = { git = "https://github.com/jeffersongoncalves/laravel-rust-github-readme" }
```

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_github_readme::GitHubReadmeServiceProvider);
    })
```

## Configuration

| Env | Default | Meaning |
|---|---|---|
| `GITHUB_TOKEN` / `GITHUB_README_TOKEN` | — | Raises GitHub's 60 requests/hour anonymous limit |
| `GITHUB_README_USER_AGENT` | `laravel-github-readme` | |
| `GITHUB_README_CHECK_INTERVAL` | `10` | Minutes the cached HTML is served without asking GitHub |
| `GITHUB_README_MISSING_TTL` | `1440` | Minutes a missing README is remembered |

## Usage

```rust
use laravel::container::Inject;
use laravel_rust_github_readme::{GitHubReadme, lazyload_images, mark_external_links, wrap_tables};

async fn show(readme: Inject<GitHubReadme>) -> Option<String> {
    let html = readme.fetch_html("https://github.com/acme/widget", None).await?;
    let html = mark_external_links(&html, "acme.dev");
    Some(wrap_tables(&lazyload_images(&html)))
}
```

How `fetch_html(url, ref)` decides what to return:

1. Inside the check window, it serves the cached HTML.
2. After the window, it asks GitHub with `If-None-Match`:
   - a `304` keeps the cache and resets the window;
   - a `200` re-renders the README;
   - a `404` is remembered for the missing TTL;
   - a network or API error serves the stale HTML.
3. `revalidate(repo, ref)` asks GitHub right away, ignoring the window.

The building blocks are public:

- `repo_from_url`
- `rewrite_relative_assets`
- `rewrite_relative_links`
- `render_markdown` (GFM: tables, strikethrough, task lists, footnotes)
- `mark_external_links`
- `lazyload_images`: `decoding="async"` on every image, `loading="lazy"` on all but the first
- `wrap_tables`: wraps each table in `<div class="md-table-scroll">`

## Testing

```bash
cargo test
```

## License

The MIT License (MIT). See [LICENSE](LICENSE.md).
