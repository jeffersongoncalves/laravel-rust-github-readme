use laravel::Application;
use laravel::config::Env;
use laravel::http::client;
use laravel_rust_github_readme::{
    GitHubReadme, lazyload_images, mark_external_links, render_markdown, repo_from_url,
    rewrite_relative_assets, rewrite_relative_links, wrap_tables,
};
use serde_json::json;

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .create()
}

#[test]
fn repo_and_rewrites() {
    assert_eq!(
        repo_from_url("https://github.com/acme/widget/tree/main?x=1").as_deref(),
        Some("acme/widget")
    );
    assert_eq!(repo_from_url("https://example.com/acme"), None);

    let md = rewrite_relative_assets(
        "![logo](./art/logo.png?raw=true) ![x](https://cdn/x.png) <img src='../.github/b.png'>",
        "acme/widget",
        Some("main"),
    );
    assert!(md.contains("(https://raw.githubusercontent.com/acme/widget/main/art/logo.png)"));
    assert!(md.contains("(https://cdn/x.png)"));
    assert!(md.contains(
        r#"<img src="https://raw.githubusercontent.com/acme/widget/main/.github/b.png""#
    ));

    let html = rewrite_relative_links(
        r##"<a href="LICENSE.md">L</a> <a href="#usage">U</a> <a href="https://x.y">X</a>"##,
        "acme/widget",
        None,
    );
    assert!(html.contains(r#"<a href="https://github.com/acme/widget/blob/HEAD/LICENSE.md">"#));
    assert!(html.contains(r##"<a href="#usage">"##));
}

#[test]
fn markdown_and_html_helpers() {
    let html = render_markdown(
        "# Hi\n\n<script>x</script>\n\n| a |\n|---|\n| 1 |\n\n[bad](javascript:alert(1))",
    );
    assert!(html.contains("<h1>Hi</h1>"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("<table>"));
    assert!(!html.contains("javascript:"));

    assert!(wrap_tables(&html).contains(r#"<div class="md-table-scroll"><table>"#));

    let links = mark_external_links(
        r#"<a href="https://other.com/x">o</a><a href="https://me.dev/y">m</a><a href="https://z.io" rel="me">z</a>"#,
        "me.dev",
    );
    assert!(
        links.contains(r#"<a href="https://other.com/x" target="_blank" rel="nofollow noopener">"#)
    );
    assert!(links.contains(r#"<a href="https://me.dev/y">"#));
    assert!(links.contains(r#"<a href="https://z.io" rel="me" target="_blank">"#));

    let imgs = lazyload_images(r#"<img src="a.png" /><img src="b.png">"#);
    assert_eq!(
        imgs,
        r#"<img src="a.png" decoding="async"><img src="b.png" decoding="async" loading="lazy">"#
    );
}

#[tokio::test]
async fn fetches_renders_and_caches() {
    app()
        .scope(async || {
            let http = client::fake()
                .with(
                    "https://api.github.com/repos/acme/widget/readme*",
                    "# Widget\n\n![l](art/l.png)",
                )
                .with(
                    "https://api.github.com/repos/acme/widget",
                    json!({ "default_branch": "main" }),
                )
                .with(
                    "https://api.github.com/repos/acme/gone/readme*",
                    client::response().status(404),
                );
            let readme = GitHubReadme::default();

            let html = readme
                .fetch_html("https://github.com/acme/widget", None)
                .await
                .unwrap();
            assert!(html.contains("<h1>Widget</h1>"));
            assert!(html.contains("https://raw.githubusercontent.com/acme/widget/main/art/l.png"));
            // Second call is served from the cache within the check window.
            readme
                .fetch_html("https://github.com/acme/widget", None)
                .await
                .unwrap();
            assert!(
                readme
                    .fetch_html("https://github.com/acme/gone", None)
                    .await
                    .is_none()
            );
            assert!(
                readme
                    .fetch_html("https://github.com/acme/gone", None)
                    .await
                    .is_none()
            );

            let sent = http.sent();
            assert_eq!(sent.len(), 3, "readme + default branch + one 404");
            assert_eq!(sent[0].header("accept"), Some("application/vnd.github.raw"));
            assert_eq!(sent[0].header("user-agent"), Some("laravel-github-readme"));
        })
        .await;
}
