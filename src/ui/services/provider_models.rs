/// Provider 草稿的模型发现旁路。
///
/// 不保存、不激活 provider，也不复用全局 ModelsList 通道；后台 I/O 有整体超时，
/// 通过表单私有 watch 回传。取消表单或更改 endpoint 后丢弃 receiver，旧请求不能串写。
use crate::core::{config::provider_store::ProviderStore, i18n};
use crate::llm::client::StarClient;
use crate::ui::state::ChatState;
use std::time::Duration;

/// 返回 true 表示粘贴由非文本表单控件接管，不能继续写共享 textarea。
pub(crate) fn paste(state: &mut ChatState, text: &str) -> bool {
    if !crate::ui::components::provider_form::is_provider_form_active(state) {
        return false;
    }
    let form = &mut state.provider_form;
    if form.model_picker.open {
        form.model_picker
            .query
            .extend(text.chars().filter(|c| !c.is_control()));
        form.model_picker.cursor = 0;
        return true;
    }
    form.on_actions || matches!(form.active_field, 0 | 4)
}

pub(crate) fn open(state: &mut ChatState) {
    let selected = state.provider_form.selected_models();
    let picker = &mut state.provider_form.model_picker;
    picker.open = true;
    if picker.models.is_empty() {
        picker.set_models(Vec::new(), &selected);
    }
    if !picker.loaded && picker.pending.is_none() {
        refresh(state);
    }
}

/// 草稿快照在 spawn 前提取，网络和配置读取均不阻塞 UI 事件循环。
pub(crate) fn refresh(state: &mut ChatState) {
    let form = &mut state.provider_form;
    if form.model_picker.pending.is_some() {
        return;
    }
    let base_url: String = form
        .base_url()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if base_url.is_empty() {
        form.model_picker.error = Some(i18n::t1("provider.models.url_required"));
        return;
    }
    let api_key: String = form
        .api_key()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let editing_id = form.editing_id.clone();
    let openai_compatible = form.provider_type() == "openai-compatible";
    let (tx, rx) = tokio::sync::watch::channel(None);
    form.model_picker.pending = Some(rx);
    form.model_picker.error = None;
    tokio::spawn(async move {
        let fetch = async {
            let key = if api_key.is_empty() {
                if let Some(id) = &editing_id {
                    ProviderStore::new()
                        .get_api_key(id)
                        .await
                        .map_err(|_| i18n::t1("provider.models.fetch_failed"))?
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            } else {
                api_key
            };
            let client = StarClient::new(
                &key,
                None,
                Some(base_url),
                Some(openai_compatible),
                editing_id,
            );
            // 上游错误可能包含响应正文及密钥前缀，不直接显示到配置面板。
            client
                .list_models()
                .await
                .map(|models| models.into_iter().map(|model| model.id).collect())
                .map_err(|_| i18n::t1("provider.models.fetch_failed"))
        };
        tokio::select! {
            _ = tx.closed() => {},
            result = tokio::time::timeout(Duration::from_secs(20), fetch) => {
                let result = result.unwrap_or_else(|_| Err(i18n::t1("provider.models.timeout")));
                let _ = tx.send(Some(result));
            }
        }
    });
}

/// 仅事件循环调用；发送完成后即使 sender 已销毁，仍先消费 watch 的最终值。
pub(crate) fn poll(state: &mut ChatState) -> bool {
    if state.provider_form.model_picker.pending.is_none() {
        return false;
    }
    let selected = state.provider_form.selected_models();
    let picker = &mut state.provider_form.model_picker;
    let Some(rx) = &mut picker.pending else {
        return false;
    };
    let result = rx.borrow_and_update().clone();
    let result = match result {
        Some(result) => result,
        None if rx.has_changed().is_err() => Err(i18n::t1("provider.models.fetch_failed")),
        None => return false,
    };
    picker.pending = None;
    match result {
        Ok(models) => {
            picker.set_models(models, &selected);
            picker.loaded = true;
            picker.error = None;
        }
        Err(error) => picker.error = Some(error),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_keeps_selection_and_does_not_change_runtime_provider() {
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("active".into());
        state.current_model = "running-model".into();
        state.provider_form.values[4] = "saved".into();
        let (tx, rx) = tokio::sync::watch::channel(None);
        state.provider_form.model_picker.pending = Some(rx);
        tx.send(Some(Ok(vec!["zeta".into(), "alpha".into()])))
            .unwrap();
        drop(tx);
        assert!(poll(&mut state));
        assert_eq!(
            state.provider_form.model_picker.models,
            ["zeta", "alpha", "saved"]
        );
        assert_eq!(state.provider_form.model(), "saved");
        assert_eq!(state.current_provider_id.as_deref(), Some("active"));
        assert_eq!(state.current_model, "running-model");
        assert!(!poll(&mut state));
    }

    #[test]
    fn failure_or_closed_channel_preserves_previous_list_and_selection() {
        let mut state = ChatState::test_fixture();
        state.provider_form.values[4] = "saved".into();
        state.provider_form.model_picker.models = vec!["saved".into()];
        let (tx, rx) = tokio::sync::watch::channel(None);
        state.provider_form.model_picker.pending = Some(rx);
        drop(tx);
        assert!(poll(&mut state));
        assert!(state.provider_form.model_picker.error.is_some());
        assert_eq!(state.provider_form.model_picker.models, ["saved"]);
        assert_eq!(state.provider_form.model(), "saved");
    }

    #[tokio::test]
    async fn provider_models_open_fetches_draft_without_runtime_update() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let mut chunk = [0; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&chunk[..count]);
            }
            let body = r#"{"data":[{"id":"zeta"},{"id":"alpha"},{"id":"zeta"}]}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
        });
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("running".into());
        state.current_model = "running-model".into();
        state.provider_form.values[2] = format!("http://{address}/v1");
        state.provider_form.values[4] = "saved".into();
        open(&mut state);
        assert!(state.provider_form.model_picker.open);
        let rx = state.provider_form.model_picker.pending.as_mut().unwrap();
        tokio::time::timeout(Duration::from_secs(5), rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(poll(&mut state));
        assert_eq!(
            state.provider_form.model_picker.models,
            ["zeta", "alpha", "saved"]
        );
        assert_eq!(state.provider_form.model(), "saved");
        assert_eq!(state.current_provider_id.as_deref(), Some("running"));
        assert_eq!(state.current_model, "running-model");
        open(&mut state);
        assert!(state.provider_form.model_picker.pending.is_none());
        server.await.unwrap();
    }

    #[test]
    fn provider_models_paste_only_filters_and_never_overwrites_selection() {
        let mut state = ChatState::test_fixture();
        state.enter_input_modal();
        state.input_context = Some(crate::ui::state::palette::InputContext::ProviderForm);
        state.provider_form.values[4] = "saved".into();
        state.provider_form.active_field = 4;
        assert!(paste(&mut state, "not-a-model"));
        assert_eq!(state.provider_form.model(), "saved");
        state.provider_form.model_picker.open = true;
        assert!(paste(&mut state, "claude-模型\r\n"));
        assert_eq!(state.provider_form.model_picker.query, "claude-模型");
        assert_eq!(state.provider_form.model(), "saved");
        state.provider_form.model_picker.open = false;
        state.provider_form.active_field = 2;
        assert!(!paste(&mut state, "http://localhost/v1"));
    }

    #[test]
    fn endpoint_invalidation_discards_in_flight_result() {
        let mut state = ChatState::test_fixture();
        let (tx, rx) = tokio::sync::watch::channel(None);
        state.provider_form.model_picker.pending = Some(rx);
        state.provider_form.cycle_type(true);
        assert!(tx
            .send(Some(Ok(vec!["old-endpoint-model".into()])))
            .is_err());
        assert!(!poll(&mut state));
        assert!(state.provider_form.model_picker.models.is_empty());
    }
}
