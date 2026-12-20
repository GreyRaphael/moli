use anyhow::{Result, bail};
use moli_renderer_v8::{
    JsRuntime, JsRuntimeOwner, RendererDocumentOptions, RendererPageCommand, RendererPageHandle,
    RendererPageReply, RendererWebStorageHandles, network::ResourceRequestClient,
};
use url::Url;

async fn load_html_page(html: &str) -> Result<(JsRuntimeOwner, RendererPageHandle)> {
    let runtime = JsRuntime::initialize();
    let loader = ResourceRequestClient::new(&moli_fetch::FetchConfig::default())?;
    let url = Url::parse("https://batch2d.test/index.html")?;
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
async fn live_and_detached_dom_bindings_preserve_identity_and_foreign_pairing() -> Result<()> {
    let html = r#"<!doctype html>
<html>
<body>
  <div id="live-root" data-kind="main"><span class="a">one</span><span class="b">two</span></div>
</body>
</html>"#;

    let (_runtime, mut page) = load_html_page(html).await?;
    let output = eval_string(
        &page,
        r#"(() => {
            // Phase 1: pure live DOM (no foreign/detached pairings yet).
            const root = document.getElementById('live-root');
            const firstBefore = root.firstChild;
            const secondBefore = firstBefore.nextSibling;
            root.setAttribute('data-step', '1');
            const liveIdentityOk =
                root.firstChild === firstBefore &&
                firstBefore.parentNode === root &&
                secondBefore.previousSibling === firstBefore &&
                root.getAttribute('data-step') === '1' &&
                document.querySelector('#live-root .b') === secondBefore;

            // Phase 2: introduce DOMParser detached document pairing and verify
            // both detached nodes and live nodes retain exact identity & methods.
            const parsed = new DOMParser().parseFromString(
                '<html><body><ul id="list"><li class="x" data-v="10">alpha</li><li class="y">beta</li></ul></body></html>',
                'text/html'
            );
            const list = parsed.getElementById('list');
            const li1 = list.firstChild;
            const li2 = li1.nextSibling;
            li1.setAttribute('data-v', '20');
            const extra = parsed.createElement('li');
            extra.className = 'z';
            extra.textContent = 'gamma';
            list.appendChild(extra);
            const detachedOk =
                parsed.querySelector('.x') === li1 &&
                li1.parentNode === list &&
                li2.nextSibling === extra &&
                li1.getAttribute('data-v') === '20' &&
                list.childNodes.length === 3;

            list.removeChild(li2);
            const detachedAfterRemoveOk =
                list.childNodes.length === 2 &&
                li1.nextSibling === extra &&
                li2.parentNode === null;

            // Adopt detached node into live DOM and ensure live identity still works.
            const adopted = document.adoptNode(extra);
            root.appendChild(adopted);
            const adoptedOk =
                adopted.parentNode === root &&
                root.lastChild === adopted &&
                adopted.textContent === 'gamma' &&
                root.firstChild === firstBefore;

            // Verify DOMException still resolves per-realm prototype via extras object.
            const err = new DOMException('bad state', 'InvalidStateError');
            const domExOk =
                err instanceof DOMException &&
                err.name === 'InvalidStateError' &&
                err.message === 'bad state' &&
                err.code === DOMException.INVALID_STATE_ERR;

            return JSON.stringify({
                liveIdentityOk,
                detachedOk,
                detachedAfterRemoveOk,
                adoptedOk,
                domExOk,
            });
        })()"#,
    )
    .await?;

    assert_eq!(
        output,
        r#"{"liveIdentityOk":true,"detachedOk":true,"detachedAfterRemoveOk":true,"adoptedOk":true,"domExOk":true}"#
    );
    page.close_async().await?;
    Ok(())
}

#[tokio::test]
async fn detached_iframe_retained_objects_stay_safe_and_repeated_unloads_succeed() -> Result<()> {
    let html = r#"<!doctype html>
<html>
<body>
  <div id="host"></div>
</body>
</html>"#;

    let (_runtime, mut page) = load_html_page(html).await?;
    let output = eval_string(
        &page,
        r#"(() => {
            const host = document.getElementById('host');

            // 1. Retain a constructor and closure from an iframe across its removal
            // to ensure breaking ContextAnnex GC cycles does not break cross-realm safety.
            const retainedFrame = document.createElement('iframe');
            host.appendChild(retainedFrame);
            const frameWin = retainedFrame.contentWindow;
            const FrameDOMException = frameWin.DOMException;
            const frameDoc = retainedFrame.contentDocument;
            const frameEl = frameDoc.createElement('div');
            frameEl.setAttribute('data-ok', 'yes');
            const frameProto = frameWin.Element.prototype;
            host.removeChild(retainedFrame);

            const detachedErr = new FrameDOMException('after unload', 'NotFoundError');
            const retainedSafe =
                detachedErr instanceof FrameDOMException &&
                !(detachedErr instanceof DOMException) &&
                detachedErr.name === 'NotFoundError' &&
                detachedErr.message === 'after unload' &&
                frameEl.getAttribute('data-ok') === 'yes' &&
                frameEl instanceof frameWin.Element &&
                Object.getPrototypeOf(Object.getPrototypeOf(Object.getPrototypeOf(frameEl))) ===
                    frameProto;

            // 2. Repeatedly create, populate, and unload iframes without retaining references.
            let cycles = 0;
            for (let i = 0; i < 12; i++) {
                const f = document.createElement('iframe');
                host.appendChild(f);
                const w = f.contentWindow;
                const d = f.contentDocument;
                const e = new w.DOMException('cycle ' + i, 'SyntaxError');
                const n = d.createElement('span');
                n.textContent = e.message;
                d.body.appendChild(n);
                if (d.querySelector('span').textContent === 'cycle ' + i) {
                    cycles += 1;
                }
                host.removeChild(f);
            }

            return JSON.stringify({
                retainedSafe,
                cycles,
                remainingIframes: document.querySelectorAll('iframe').length,
            });
        })()"#,
    )
    .await?;

    assert_eq!(
        output,
        r#"{"retainedSafe":true,"cycles":12,"remainingIframes":0}"#
    );

    // 3. Repeated `document.open()/write()/close()` replacement + multiple page
    // create/close cycles on the same JsRuntime reuse the isolate cleanly.
    for round in 0..3 {
        let output = eval_string(
            &page,
            &format!(
                r#"(() => {{
                    document.open();
                    document.write('<!doctype html><html><body><p id="round">r-{round}</p></body></html>');
                    document.close();
                    return document.getElementById('round').textContent + ':' + (new DOMException('ok', 'AbortError').name);
                }})()"#
            ),
        )
        .await?;
        assert_eq!(output, format!("r-{round}:AbortError"));
    }

    page.close_async().await?;

    // 4. Create and tear down several full pages on the same JsRuntime, ensuring
    // `close_page_context_resources_for_context_teardown` (`clear_all_slots()`)
    // cleanly releases contexts without interfering with subsequent pages.
    let loader = ResourceRequestClient::new(&moli_fetch::FetchConfig::default())?;
    for page_idx in 0..4 {
        let url = Url::parse(&format!("https://batch2d.test/page-{page_idx}.html"))?;
        let (mut next_page, _, _, _, _) = _runtime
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
                format!(
                    "<!doctype html><html><body><div id=\"p\">page-{page_idx}</div></body></html>"
                ),
                RendererDocumentOptions::default(),
            )
            .await?;
        let text = eval_string(
            &next_page,
            "document.getElementById('p').textContent + ':' + (new DOMException('x', 'SyntaxError').name)",
        )
        .await?;
        assert_eq!(text, format!("page-{page_idx}:SyntaxError"));
        next_page.close_async().await?;
    }

    Ok(())
}

#[test]
fn extras_binding_object_private_slots_do_not_pin_context_annex_against_gc() {
    use std::{cell::Cell, pin::pin, rc::Rc};

    struct AnnexDropCounter(Rc<Cell<usize>>);
    impl Drop for AnnexDropCounter {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    // Ensure V8 platform is initialized via JsRuntime.
    let _runtime = JsRuntime::initialize();

    let dropped = Rc::new(Cell::new(0));
    let mut isolate = v8::Isolate::new(Default::default());
    const CONTEXT_COUNT: usize = 8;

    for _ in 0..CONTEXT_COUNT {
        let scope = pin!(v8::HandleScope::new(&mut isolate));
        let scope = &mut scope.init();
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let _ = context.set_slot(Rc::new(AnnexDropCounter(Rc::clone(&dropped))));

        // Mirror the exact GC-traced storage pattern used by IntrinsicInterfaceRegistry,
        // DomExceptionPrototype, and ContextWindowWrapper on `extras_binding_object`.
        let extras = context.get_extras_binding_object(scope);
        let array = v8::Array::new(scope, 3);
        let obj_a = v8::Object::new(scope);
        let obj_b = v8::Object::new(scope);
        let obj_c = v8::Object::new(scope);
        let _ = array.set_index(scope, 0, obj_a.into());
        let _ = array.set_index(scope, 1, obj_b.into());
        let _ = array.set_index(scope, 2, obj_c.into());
        moli_v8_util::set_private_value(scope, extras, "__moliGcProbeArray", array.into());
        moli_v8_util::set_private_value(scope, extras, "__moliGcProbeSingle", obj_a.into());
        context.detach_global();

        // Still readable after detach_global while context is alive.
        assert!(
            moli_v8_util::get_private_object(scope, extras, "__moliGcProbeSingle")
                .is_some_and(|v| v.strict_equals(obj_a.into()))
        );
    }

    for _ in 0..4 {
        isolate.low_memory_notification();
    }
    assert_eq!(
        dropped.get(),
        CONTEXT_COUNT,
        "detached contexts with extras_binding_object private slots must be GC-collected along with ContextAnnex"
    );
}
