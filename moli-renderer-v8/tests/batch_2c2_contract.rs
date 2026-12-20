use anyhow::{Result, bail};
use moli_renderer_v8::{
    JsRuntime, JsRuntimeOwner, RendererDocumentOptions, RendererPageCommand, RendererPageHandle,
    RendererPageReply, RendererWebStorageHandles, network::ResourceRequestClient,
    protocol_types::LayoutPolicy,
};
use url::Url;

async fn load_html_page(html: &str) -> Result<(JsRuntimeOwner, RendererPageHandle)> {
    let runtime = JsRuntime::initialize();
    runtime
        .renderer_owner_handle()
        .configure_layout_policy(LayoutPolicy::OnDemand)?;
    let loader = ResourceRequestClient::new(&moli_fetch::FetchConfig::default())?;
    let url = Url::parse("https://batch2c2.test/index.html")?;
    let (page, _, _, _, _) = runtime
        .create_html_page_from_response(
            url.clone(),
            url,
            None,
            false,
            0,
            200,
            vec![("content-type".to_owned(), "text/html".to_owned())],
            &loader,
            RendererWebStorageHandles::ephemeral(),
            html.to_owned(),
            RendererDocumentOptions::default(),
        )
        .await?;
    Ok((runtime, page))
}

async fn eval_string(page: &RendererPageHandle, expression: &str) -> Result<String> {
    let (reply, _) = page
        .run_async_command(RendererPageCommand::EvaluateExpression {
            expression: expression.to_owned(),
            await_promise: false,
        })
        .await?;
    match reply {
        RendererPageReply::RuntimeEvaluationResult(result) => {
            let payload = result.into_protocol_payload();
            if let Some(exception) = payload.get("exceptionDetails") {
                bail!("JS exception evaluating expression: {exception}");
            }
            let value = payload
                .get("value")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("expected string result, got {payload}"))?;
            Ok(value.to_owned())
        }
        _ => bail!("unexpected renderer page reply"),
    }
}

#[tokio::test]
async fn pre_resolve_dfs_preserves_bloom_descendant_rules_and_sibling_sharing() -> Result<()> {
    let html = r#"<!doctype html>
<html>
<head>
<style>
  body { margin: 0; }
  #app .section .card { height: 24px; background: rgb(10, 20, 30); }
  #app .other .card { height: 40px; background: rgb(30, 20, 10); }
  #app .section .card .inner span.badge { color: rgb(255, 0, 128); font-size: 14px; }
  #app .other .card .inner span.badge { color: rgb(0, 0, 255); }
  .hidden-box { display: none; }
  .hidden-box span { color: rgb(1, 2, 3); }
</style>
</head>
<body>
  <main id="app">
    <section class="section" id="sec"></section>
    <div class="hidden-box" id="hidden-box"><span id="hidden-child">x</span></div>
    <div hidden id="attr-hidden"><span id="attr-hidden-child">y</span></div>
  </main>
</body>
</html>"#;

    let (_runtime, mut page) = load_html_page(html).await?;
    let output = eval_string(
        &page,
        r#"(() => {
            const sec = document.getElementById('sec');
            for (let i = 0; i < 32; i++) {
                const card = document.createElement('div');
                card.className = 'card';
                card.id = 'card-' + i;
                const inner = document.createElement('div');
                inner.className = 'inner';
                const badge = document.createElement('span');
                badge.className = 'badge';
                badge.textContent = 'item ' + i;
                inner.appendChild(badge);
                card.appendChild(inner);
                sec.appendChild(card);
            }
            // Force layout pre-resolution across the entire 32-card wide/deep tree.
            const firstRect = document.getElementById('card-0').getBoundingClientRect();
            const lastRect = document.getElementById('card-31').getBoundingClientRect();
            const badges = document.querySelectorAll('#app .section .card .inner span.badge');
            const colorsOk = Array.from(badges).every(
                (el) => getComputedStyle(el).color === 'rgb(255, 0, 128)'
            );
            const hiddenDisplay = getComputedStyle(document.getElementById('hidden-box')).display;
            // Mutate one sibling class dynamically to ensure incremental pre-resolve stays accurate.
            sec.className = 'other';
            const afterRect = document.getElementById('card-15').getBoundingClientRect();
            const afterColor = getComputedStyle(
                document.querySelector('#card-15 .badge')
            ).color;
            return JSON.stringify({
                count: badges.length,
                firstHeight: Math.round(firstRect.height),
                lastTop: Math.round(lastRect.top),
                colorsOk,
                hiddenDisplay,
                afterHeight: Math.round(afterRect.height),
                afterColor,
            });
        })()"#,
    )
    .await?;

    assert_eq!(
        output,
        r#"{"count":32,"firstHeight":24,"lastTop":744,"colorsOk":true,"hiddenDisplay":"none","afterHeight":40,"afterColor":"rgb(0, 0, 255)"}"#
    );
    page.close_async().await?;
    Ok(())
}

#[tokio::test]
async fn document_query_selector_short_circuits_and_matches_first_in_tree_order() -> Result<()> {
    let html = r#"<!doctype html>
<html>
<body>
  <div id="root">
    <section class="group" data-idx="1">
      <p class="item" id="dup">first</p>
      <span class="marker"></span>
    </section>
    <section class="group" data-idx="2">
      <p class="item" id="dup">second</p>
    </section>
  </div>
</body>
</html>"#;

    let (_runtime, mut page) = load_html_page(html).await?;
    let output = eval_string(
        &page,
        r#"(() => {
            const firstItem = document.querySelector('.item');
            const allItems = document.querySelectorAll('.item');
            const firstHas = document.querySelector('section:has(.marker)');
            const dupId = document.querySelector('#dup');
            const missing = document.querySelector('.does-not-exist');

            const host = document.createElement('div');
            document.body.appendChild(host);
            const sr = host.attachShadow({ mode: 'open' });
            sr.innerHTML = '<em class="s">one</em><em class="s">two</em>';
            const shadowFirst = sr.querySelector('.s').textContent;

            const parsed = new DOMParser().parseFromString(
                '<html><body><b class="p">alpha</b><b class="p">beta</b></body></html>',
                'text/html'
            );
            const detachedFirst = parsed.querySelector('.p').textContent;

            return JSON.stringify({
                sameFirst: firstItem === allItems[0],
                firstText: firstItem.textContent,
                hasIdx: firstHas.getAttribute('data-idx'),
                dupFirst: dupId.textContent,
                missingNull: missing === null,
                shadowFirst,
                detachedFirst,
            });
        })()"#,
    )
    .await?;

    assert_eq!(
        output,
        r#"{"sameFirst":true,"firstText":"first","hasIdx":"1","dupFirst":"first","missingNull":true,"shadowFirst":"one","detachedFirst":"alpha"}"#
    );
    page.close_async().await?;
    Ok(())
}

#[tokio::test]
async fn scroll_anchoring_removal_preserves_exact_scroll_offsets_across_batches() -> Result<()> {
    let html = r#"<!doctype html>
<html>
<head>
<style>
  html, body { margin: 0; padding: 0; }
  .item { height: 20px; }
  #nth-list > div { height: 20px; }
  #nth-list > div:first-child { height: 50px; }
</style>
</head>
<body style="min-height: 4000px;"></body>
</html>"#;

    let (_runtime, mut page) = load_html_page(html).await?;
    let output = eval_string(
        &page,
        r#"(() => {
            // 1. Forward batch removal of 15 items (20px each) strictly above scrollY=400.
            const forwardList = document.createElement('div');
            const forwardItems = [];
            for (let i = 0; i < 20; i++) {
                const el = document.createElement('div');
                el.className = 'item';
                forwardList.appendChild(el);
                forwardItems.push(el);
            }
            document.body.appendChild(forwardList);
            window.scrollTo(0, 400);
            for (let i = 0; i < 15; i++) {
                forwardList.removeChild(forwardItems[i]);
            }
            const afterForward = window.pageYOffset; // 400 - 15*20 = 100

            // 2. Reverse batch removal of 5 items above scrollY=200.
            forwardList.remove();
            const revList = document.createElement('div');
            const revItems = [];
            for (let i = 0; i < 10; i++) {
                const el = document.createElement('div');
                el.className = 'item';
                revList.appendChild(el);
                revItems.push(el);
            }
            document.body.appendChild(revList);
            window.scrollTo(0, 200);
            for (let i = 9; i >= 5; i--) {
                revList.removeChild(revItems[i]);
            }
            const afterReverse = window.pageYOffset; // 200 - 5*20 = 100

            // 3. Below-viewport batch removal + display:none / <script> removal keeps scrollY unchanged.
            revList.remove();
            const spacer = document.createElement('div');
            spacer.style.height = '300px';
            document.body.appendChild(spacer);
            const belowList = document.createElement('div');
            const belowItems = [];
            for (let i = 0; i < 10; i++) {
                const el = document.createElement('div');
                el.className = 'item';
                belowList.appendChild(el);
                belowItems.push(el);
            }
            document.body.appendChild(belowList);
            const hiddenEl = document.createElement('div');
            hiddenEl.style.display = 'none';
            hiddenEl.style.height = '50px';
            document.body.insertBefore(hiddenEl, spacer);
            const scriptEl = document.createElement('script');
            document.head.appendChild(scriptEl);
            window.scrollTo(0, 200);
            hiddenEl.remove();
            scriptEl.remove();
            for (const el of belowItems) {
                belowList.removeChild(el);
            }
            const afterBelowAndHidden = window.pageYOffset; // unchanged: 200

            // 4. overflow-anchor: none excludes scroll anchoring.
            const noAnchorWrap = document.createElement('div');
            noAnchorWrap.style.overflowAnchor = 'none';
            const noAnchorChild = document.createElement('div');
            noAnchorChild.style.height = '40px';
            noAnchorWrap.appendChild(noAnchorChild);
            document.body.insertBefore(noAnchorWrap, spacer);
            window.scrollTo(0, 200);
            noAnchorWrap.removeChild(noAnchorChild);
            const afterNoAnchor = window.pageYOffset; // unchanged: 200

            // 5. :first-child invalidation changes next sibling height (20px -> 50px);
            // batch must notice style invalidation and re-measure accurately.
            spacer.remove();
            belowList.remove();
            noAnchorWrap.remove();
            const nthList = document.createElement('div');
            nthList.id = 'nth-list';
            const n0 = document.createElement('div');
            const n1 = document.createElement('div');
            const n2 = document.createElement('div');
            nthList.append(n0, n1, n2);
            document.body.appendChild(nthList);
            window.scrollTo(0, 150);
            nthList.removeChild(n0); // n0 was :first-child (50px) -> scrollY = 100
            nthList.removeChild(n1); // n1 became :first-child (50px!) -> scrollY = 50
            const afterNthInvalidation = window.pageYOffset;

            // 6. Straddling viewport top (top = -10, height = 30 -> delta = 10) + follow-up removal.
            nthList.remove();
            const s1 = document.createElement('div');
            s1.style.height = '30px';
            const s2 = document.createElement('div');
            s2.style.height = '20px';
            document.body.append(s1, s2);
            window.scrollTo(0, 10);
            document.body.removeChild(s1); // top=-10, h=30 -> delta=10 -> scrollY=0
            const afterStraddle = window.pageYOffset;

            // 7. Explicit window.scrollTo between removals resets batch.
            s2.remove();
            const p1 = document.createElement('div');
            p1.style.height = '20px';
            const p2 = document.createElement('div');
            p2.style.height = '20px';
            document.body.append(p1, p2);
            window.scrollTo(0, 30);
            document.body.removeChild(p1);
            const afterFirst = window.pageYOffset; // 10
            window.scrollTo(0, 30);
            document.body.removeChild(p2);
            const afterScrollReset = window.pageYOffset; // 10

            return JSON.stringify({
                afterForward,
                afterReverse,
                afterBelowAndHidden,
                afterNoAnchor,
                afterNthInvalidation,
                afterStraddle,
                afterFirst,
                afterScrollReset,
            });
        })()"#,
    )
    .await?;

    assert_eq!(
        output,
        r#"{"afterForward":100,"afterReverse":100,"afterBelowAndHidden":200,"afterNoAnchor":200,"afterNthInvalidation":50,"afterStraddle":0,"afterFirst":10,"afterScrollReset":10}"#
    );
    page.close_async().await?;
    Ok(())
}
