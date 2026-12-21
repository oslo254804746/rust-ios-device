//! Owned session state and independent cleanup shared by finite and interactive tasks.
use super::control::{self, Budget};
use anyhow::{Context, Result};
use ios_core::{
    device::ServiceStream,
    webinspector::{AutomationSession, InspectorSession, WebInspectorClient},
};
use std::time::Duration;

pub(super) const CLEANUP_BUDGET: Duration = Duration::from_secs(5);

pub(in crate::cmd::webinspector) enum Session {
    None,
    Inspector {
        session: InspectorSession,
        attached: bool,
    },
    Automation {
        session: AutomationSession,
        attached: bool,
        application_id: String,
    },
}

pub(super) fn cap(
    client: &mut WebInspectorClient<ServiceStream>,
    budget: Budget,
) -> Result<Duration> {
    let remaining = budget.remaining()?;
    client.set_operation_timeout(Some(remaining));
    Ok(remaining)
}

/// Evaluate a shell expression, settling the returned wrapper Promise via
/// `Runtime.awaitPromise` when lexical console rewriting wrapped top-level `await`.
pub(super) async fn evaluate_shell_expression(
    client: &mut WebInspectorClient<ServiceStream>,
    session: &mut InspectorSession,
    expression: &str,
    no_rewrite: bool,
    budget: Budget,
) -> Result<serde_json::Value> {
    let prepared = super::super::shell::prepare_shell_expression(expression, no_rewrite);
    let remaining = cap(client, budget)?;
    let mut response = session
        .send_command_and_wait(
            client,
            "Runtime.evaluate",
            super::super::workflows::runtime_evaluate_params_with_return_by_value(
                &prepared.expression,
                !prepared.awaited,
            ),
            remaining,
        )
        .await?;
    if prepared.awaited && super::super::workflows::runtime_evaluation_error(&response).is_none() {
        if let Some(object_id) = super::super::workflows::runtime_remote_object(&response)
            .and_then(|remote| remote.get("objectId"))
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
        {
            let remaining = cap(client, budget)?;
            response = session
                .send_command_and_wait(
                    client,
                    "Runtime.awaitPromise",
                    super::super::workflows::runtime_await_promise_params(&object_id),
                    remaining,
                )
                .await?;
        }
    }
    Ok(response)
}

pub(in crate::cmd::webinspector) async fn cleanup(
    client: &mut WebInspectorClient<ServiceStream>,
    owner: &mut Session,
    duration: Duration,
) -> Result<()> {
    if !client.is_usable()
        || matches!(
            owner,
            Session::None
                | Session::Inspector {
                    attached: false,
                    ..
                }
                | Session::Automation {
                    attached: false,
                    ..
                }
        )
    {
        return Ok(());
    }
    let budget = Budget::new(duration, "cleanup")?;
    let result = match owner {
        Session::Inspector { session, .. } => {
            budget
                .drive(
                    Box::pin(async {
                        cap(client, budget)?;
                        client
                            .send_socket_teardown(
                                session.session_id(),
                                session.application_id(),
                                session.page_id(),
                            )
                            .await?;
                        Ok(())
                    }),
                    std::future::pending::<std::io::Result<()>>(),
                )
                .await
        }
        Session::Automation {
            session,
            application_id,
            ..
        } => cleanup_automation_with_budget(client, session, application_id, budget).await,
        Session::None => Ok(()),
    };
    result.context("webinspector session cleanup failed")
}

#[cfg(test)]
pub(in crate::cmd::webinspector) async fn cleanup_automation(
    client: &mut WebInspectorClient<ServiceStream>,
    session: &mut AutomationSession,
    application_id: &str,
    duration: Duration,
) -> Result<()> {
    if !client.is_usable() {
        return Ok(());
    }
    let budget = Budget::new(duration, "cleanup")?;
    cleanup_automation_with_budget(client, session, application_id, budget)
        .await
        .context("webinspector session cleanup failed")
}

pub(in crate::cmd::webinspector) async fn cleanup_automation_with_budget(
    client: &mut WebInspectorClient<ServiceStream>,
    session: &mut AutomationSession,
    application_id: &str,
    budget: Budget,
) -> Result<()> {
    let stop = budget
        .drive(
            Box::pin(async {
                cap(client, budget)?;
                session
                    .stop_session(client)
                    .await
                    .map_err(anyhow::Error::from)
            }),
            std::future::pending::<std::io::Result<()>>(),
        )
        .await;
    let socket = if client.is_usable() {
        budget
            .drive(
                Box::pin(async {
                    cap(client, budget)?;
                    client
                        .send_socket_teardown(
                            session.session_id(),
                            application_id,
                            session.page_id(),
                        )
                        .await
                        .map_err(anyhow::Error::from)
                }),
                std::future::pending::<std::io::Result<()>>(),
            )
            .await
    } else {
        Ok(())
    };
    control::finish(stop, socket)
}
