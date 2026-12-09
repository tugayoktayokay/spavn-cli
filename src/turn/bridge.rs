use super::*;

#[cfg(unix)]
pub(crate) fn run_bridge(
    sock: &str,
    endpoint: ModelEndpoint,
    mut ctx: ToolContext,
    messages: Vec<ChatMessage>,
    session_file: PathBuf,
) {
    use spavn::events::{self, Event};
    ctx.can_prompt = true;
    let bridge = match spavn::bridge::connect(
        sock,
        spavn::bridge::Shared::new(endpoint, ctx, messages, session_file),
    ) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    {
        let mut shared = bridge.lock();
        shared.ctx.approver = bridge.approver();
        events::emit(shared.session_ready());
    }
    while !bridge.shutdown_requested() {
        let Some(pending) = bridge.take_prompt() else {
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        };
        bridge.set_busy(true);
        events::set_turn(pending.turn);
        let started = std::time::Instant::now();
        let (expanded, skills) = spavn::skills::expand_inline_skills(&pending.text);
        events::emit(Event::TurnStarted {
            prompt: pending.text.clone(),
            skills,
        });
        // Take the turn's state out, run without the lock, then put it back.
        let (endpoint, mut ctx, mut messages, session, show_thinking) = {
            let mut shared = bridge.lock();
            let (decorated, _) = spavn::spavn_engine::decorate_user_prompt(
                expanded,
                shared.role,
                &pending.text,
                shared.ctx.phase,
            );
            let user_msg = ChatMessage::user(decorated);
            append_message(&shared.session, &user_msg);
            shared.messages.push(user_msg);
            shared.ctx.current_model = shared.endpoint.key.clone();
            shared.ctx.current_prompt = pending.text.clone();
            (
                shared.endpoint.clone(),
                shared.ctx.clone(),
                std::mem::take(&mut shared.messages),
                shared.session.clone(),
                shared.show_thinking,
            )
        };
        let steps_before = ctx.tool_step_counter;
        let res = run_agent_turn(
            &endpoint,
            &mut ctx,
            &mut messages,
            &session,
            show_thinking,
            None,
            true,
        );
        let turn_steps = ctx
            .tool_step_counter
            .saturating_sub(steps_before)
            .max(usize::from(res.is_ok()));
        let reply = messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.content.clone());
        {
            let mut shared = bridge.lock();
            shared.ctx = ctx;
            shared.messages = messages;
        }
        bridge.refresh_snapshot();
        let ok = match res {
            Ok(()) => {
                if let Some(text) = reply {
                    events::emit(Event::MessageFinal { text });
                }
                true
            }
            Err(message) => {
                events::emit(Event::Error {
                    message,
                    retryable: true,
                    tool_call_id: None,
                });
                false
            }
        };
        events::emit(Event::TurnFinished {
            ok,
            steps: turn_steps,
            duration_ms: started.elapsed().as_millis() as u64,
        });
        bridge.set_busy(false);
    }
    events::emit(Event::BridgeClosed {
        reason: "shutdown",
        code: Some(0),
    });
}
