//! In-dialog sends report their method and a typed dispatch stage. A dialog
//! that does not exist is `DialogUnavailable` for every method.

use std::sync::Arc;

use rvoip_sip_core::Method;
use rvoip_sip_dialog::api::unified::{
    ByeRequestOptions, InfoRequestOptions, NotifyRequestOptions, ReferRequestOptions,
    UnifiedDialogApi, UpdateRequestOptions,
};
use rvoip_sip_dialog::config::DialogManagerConfig;
use rvoip_sip_dialog::dialog::DialogId;
use rvoip_sip_dialog::{RequestDispatchError, RequestDispatchKind};

fn assert_unavailable<T>(result: Result<T, RequestDispatchError>, method: Method) {
    let Err(error) = result else {
        panic!("{method} on an unknown dialog must fail");
    };
    assert_eq!(error.method(), &method);
    assert_eq!(
        error.kind(),
        RequestDispatchKind::DialogUnavailable,
        "{method}: {error:?}"
    );
}

#[tokio::test]
async fn unknown_dialog_is_dialog_unavailable_for_every_in_dialog_method() {
    let config = DialogManagerConfig::hybrid("127.0.0.1:0".parse().unwrap())
        .with_from_uri("sip:dispatch@127.0.0.1")
        .build();
    let api = Arc::new(UnifiedDialogApi::create(config).await.expect("dialog API"));
    api.start().await.expect("start dialog API");
    let dialog_id = DialogId::new();

    assert_unavailable(
        api.send_bye_with_options_classified(&dialog_id, ByeRequestOptions::default())
            .await,
        Method::Bye,
    );
    assert_unavailable(
        api.send_refer_with_options_classified(
            &dialog_id,
            ReferRequestOptions {
                refer_to: "sip:target@127.0.0.1".into(),
                ..Default::default()
            },
        )
        .await,
        Method::Refer,
    );
    assert_unavailable(
        api.send_info_with_options_classified(&dialog_id, InfoRequestOptions::default())
            .await,
        Method::Info,
    );
    assert_unavailable(
        api.send_update_with_options_classified(&dialog_id, UpdateRequestOptions::default())
            .await,
        Method::Update,
    );
    assert_unavailable(
        api.send_notify_with_options_classified(
            &dialog_id,
            NotifyRequestOptions {
                event: "refer".into(),
                ..Default::default()
            },
        )
        .await,
        Method::Notify,
    );
    assert_unavailable(
        api.send_request_in_dialog_classified(&dialog_id, Method::Info, None)
            .await,
        Method::Info,
    );

    api.stop().await.expect("stop dialog API");
}
