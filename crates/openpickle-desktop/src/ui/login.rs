//! Sign-in with SMS, browser-based Kakao OAuth, Apple identityToken, or session token.

use gpui::{
    App, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString,
    Stateful, Subscription, Window, div, prelude::*, px,
};

use crate::{
    theme,
    ui::input::{InputEvent, TextInput},
};

pub enum LoginEvent {
    StartKakao(u64),
    CancelKakao,
    /// Manual redirect URL or authorization code pasted when the OS scheme handler did not return.
    CompleteKakao(String),
    /// The user asked for a code to be texted to this number (E.164).
    RequestCode(String),
    /// The user typed the code they received.
    VerifyCode(String),
    /// Sign in with a captured native Apple identityToken JWT (+ optional nonce).
    SignInApple {
        identity_token: String,
        nonce: Option<String>,
    },
    /// Sign in with an independent Pickle `login_session_token` (`ls_...`).
    SignInToken(String),
}

enum Step {
    Kakao,
    Apple,
    Token,
    Phone {
        verification_required: bool,
    },
    /// Waiting for the code texted to this number.
    Code(SharedString),
}

pub struct LoginView {
    step: Step,
    phone: Entity<TextInput>,
    code: Entity<TextInput>,
    kakao_code: Entity<TextInput>,
    apple_token: Entity<TextInput>,
    apple_nonce: Entity<TextInput>,
    session_token: Entity<TextInput>,
    busy: bool,
    kakao_submitting: bool,
    kakao_attempt: u64,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LoginEvent> for LoginView {}

impl LoginView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let phone = cx.new(|cx| TextInput::new("010-1234-5678", cx));
        let code = cx.new(|cx| TextInput::new("6-digit code", cx));
        let kakao_code = cx.new(|cx| TextInput::new("Paste redirect URL or code", cx));
        let apple_token = cx.new(|cx| TextInput::new("Apple identityToken (eyJ...)", cx));
        let apple_nonce = cx.new(|cx| TextInput::new("Nonce (optional)", cx));
        let session_token = cx.new(|cx| TextInput::new("Login session token (ls_...)", cx));
        let on_input = |this: &mut Self,
                        _: Entity<TextInput>,
                        event: &InputEvent,
                        cx: &mut Context<Self>| match event {
            InputEvent::Submitted(_) => this.submit(cx),
            InputEvent::Changed => {
                this.error = None;
                cx.notify();
            }
            InputEvent::Selected => {}
        };
        let on_kakao_input = |this: &mut Self,
                              _: Entity<TextInput>,
                              event: &InputEvent,
                              cx: &mut Context<Self>| match event {
            InputEvent::Submitted(_) => this.submit_kakao_code(cx),
            InputEvent::Changed => {
                this.error = None;
                cx.notify();
            }
            InputEvent::Selected => {}
        };
        let subscriptions = vec![
            cx.subscribe(&phone, on_input),
            cx.subscribe(&code, on_input),
            cx.subscribe(&kakao_code, on_kakao_input),
            cx.subscribe(&apple_token, on_input),
            cx.subscribe(&apple_nonce, on_input),
            cx.subscribe(&session_token, on_input),
        ];
        Self {
            step: Step::Phone {
                verification_required: false,
            },
            phone,
            code,
            kakao_code,
            apple_token,
            apple_nonce,
            session_token,
            busy: false,
            kakao_submitting: false,
            kakao_attempt: 0,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    /// The code was texted; ask for it.
    pub fn code_requested(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(phone) = normalize_phone(self.phone.read(cx).text()) else {
            return;
        };
        self.step = Step::Code(phone.into());
        self.busy = false;
        self.error = None;
        window.focus(&self.code.focus_handle(cx), cx);
        cx.notify();
    }

    /// The last request failed; show why and let the user try again.
    pub fn failed(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        if matches!(self.step, Step::Kakao) {
            self.step = Step::Phone {
                verification_required: false,
            };
        }
        self.busy = false;
        self.kakao_submitting = false;
        self.error = Some(message.into());
        cx.notify();
    }

    pub fn kakao_cancelled(&mut self, cx: &mut Context<Self>) {
        self.step = Step::Phone {
            verification_required: false,
        };
        self.busy = false;
        self.kakao_submitting = false;
        self.error = None;
        cx.notify();
    }

    pub fn kakao_phone_verification_required(
        &mut self,
        attempt: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_kakao_attempt(attempt) {
            return;
        }
        self.step = Step::Phone {
            verification_required: true,
        };
        self.busy = false;
        self.kakao_submitting = false;
        self.error = None;
        window.focus(&self.phone.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn is_kakao_attempt(&self, attempt: u64) -> bool {
        matches!(self.step, Step::Kakao) && self.kakao_attempt == attempt
    }

    fn start_kakao(&mut self, cx: &mut Context<Self>) {
        if self.busy || !matches!(self.step, Step::Phone { .. }) {
            return;
        }
        self.kakao_attempt += 1;
        self.step = Step::Kakao;
        self.busy = true;
        self.kakao_submitting = false;
        self.kakao_code
            .update(cx, |input, cx| input.set_text("", cx));
        self.error = None;
        cx.emit(LoginEvent::StartKakao(self.kakao_attempt));
        cx.notify();
    }

    fn submit_kakao_code(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.step, Step::Kakao) || self.kakao_submitting {
            return;
        }
        let pasted = self.kakao_code.read(cx).text().trim().to_owned();
        if pasted.is_empty() {
            self.error = Some("Paste the Kakao redirect URL or authorization code.".into());
            cx.notify();
            return;
        }
        if let Err(err) = openpickle_api::kakao::KakaoConfig::default().parse_code(&pasted) {
            self.error = Some(err.to_string().into());
            cx.notify();
            return;
        }
        self.kakao_submitting = true;
        self.error = None;
        cx.emit(LoginEvent::CompleteKakao(pasted));
        cx.notify();
    }

    fn start_apple(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !matches!(self.step, Step::Phone { .. }) {
            return;
        }
        self.step = Step::Apple;
        self.error = None;
        window.focus(&self.apple_token.focus_handle(cx), cx);
        cx.notify();
    }

    fn start_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !matches!(self.step, Step::Phone { .. }) {
            return;
        }
        self.step = Step::Token;
        self.error = None;
        window.focus(&self.session_token.focus_handle(cx), cx);
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        match &self.step {
            Step::Kakao => return,
            Step::Apple => {
                let token = self.apple_token.read(cx).text().trim().to_owned();
                let nonce = self.apple_nonce.read(cx).text().trim().to_owned();
                if token.split('.').count() != 3 {
                    self.error = Some("Paste a valid Apple identityToken JWT (eyJ...).".into());
                } else {
                    self.busy = true;
                    self.error = None;
                    cx.emit(LoginEvent::SignInApple {
                        identity_token: token,
                        nonce: (!nonce.is_empty()).then_some(nonce),
                    });
                }
            }
            Step::Token => {
                let token = self.session_token.read(cx).text().trim().to_owned();
                if token.is_empty() {
                    self.error = Some("Paste a Pickle login session token (ls_...).".into());
                } else {
                    self.busy = true;
                    self.error = None;
                    cx.emit(LoginEvent::SignInToken(token));
                }
            }
            Step::Phone { .. } => match normalize_phone(self.phone.read(cx).text()) {
                Some(phone) => {
                    self.busy = true;
                    self.error = None;
                    cx.emit(LoginEvent::RequestCode(phone));
                }
                None => {
                    self.error = Some("Enter a mobile number, for example 010-1234-5678.".into())
                }
            },
            Step::Code(_) => {
                let code: String = self
                    .code
                    .read(cx)
                    .text()
                    .chars()
                    .filter(char::is_ascii_digit)
                    .collect();
                if code.len() == 6 {
                    self.busy = true;
                    self.error = None;
                    cx.emit(LoginEvent::VerifyCode(code));
                } else {
                    self.error = Some("The code has 6 digits.".into());
                }
            }
        }
        cx.notify();
    }

    fn use_another_number(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy && matches!(self.step, Step::Apple | Step::Token) {
            return;
        }
        if matches!(self.step, Step::Kakao) {
            cx.emit(LoginEvent::CancelKakao);
        }
        self.code.update(cx, |code, cx| code.set_text("", cx));
        self.kakao_code.update(cx, |code, cx| code.set_text("", cx));
        self.apple_token
            .update(cx, |input, cx| input.set_text("", cx));
        self.apple_nonce
            .update(cx, |input, cx| input.set_text("", cx));
        self.session_token
            .update(cx, |input, cx| input.set_text("", cx));
        window.focus(&self.phone.focus_handle(cx), cx);
        self.kakao_cancelled(cx);
    }
}

/// Turns what people type into E.164. A number without a country code is taken as Korean.
pub fn normalize_phone(input: &str) -> Option<String> {
    let international = input.trim_start().starts_with('+');
    let digits: String = input.chars().filter(char::is_ascii_digit).collect();
    let number = if international {
        digits
    } else {
        format!("82{}", digits.strip_prefix('0')?)
    };
    (8..=15)
        .contains(&number.len())
        .then(|| format!("+{number}"))
}

fn field(id: &'static str, input: &Entity<TextInput>) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .h(px(53.))
        .px(px(20.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(theme::alpha(theme::CHROME, 0.94))
        .border_1()
        .border_color(theme::color(theme::HAIRLINE))
        .child(input.clone())
}

impl Focusable for LoginView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.step {
            Step::Phone { .. } => self.phone.focus_handle(cx),
            Step::Kakao => self.kakao_code.focus_handle(cx),
            Step::Apple => self.apple_token.focus_handle(cx),
            Step::Token => self.session_token.focus_handle(cx),
            Step::Code(_) => self.code.focus_handle(cx),
        }
    }
}

impl Render for LoginView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let waiting = matches!(self.step, Step::Kakao);
        let is_apple = matches!(self.step, Step::Apple);
        let (prompt, input, action): (SharedString, _, _) = match &self.step {
            Step::Kakao => (
                "Complete sign-in in your browser…".into(),
                field("kakao-code", &self.kakao_code),
                "Finish sign-in",
            ),
            Step::Apple => (
                "Sign in with an Apple identityToken".into(),
                field("apple-token", &self.apple_token),
                "Sign in with Apple",
            ),
            Step::Token => (
                "Sign in with an independent Pickle session token".into(),
                field("session-token", &self.session_token),
                "Sign in with token",
            ),
            Step::Phone {
                verification_required,
            } => (
                if *verification_required {
                    "Kakao sign-in needs phone verification. Sign in by text message instead."
                } else {
                    "Sign in with your phone number"
                }
                .into(),
                field("phone", &self.phone),
                "Text me a code",
            ),
            Step::Code(phone) => (
                format!("Enter the code sent to {phone}").into(),
                field("code", &self.code),
                "Sign in",
            ),
        };
        let button = div()
            .id("submit")
            .debug_selector(|| "submit".into())
            .w_full()
            .h(px(50.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme::color(theme::TEXT))
            .text_color(theme::color(theme::CHROME))
            .font_weight(FontWeight::MEDIUM)
            .when(self.busy, |button| button.opacity(0.5))
            .when(!self.busy, |button| button.cursor_pointer())
            .child(if self.busy { "One moment…" } else { action })
            .on_click(cx.listener(|this, _, _, cx| this.submit(cx)));

        let mut form = div()
            .w_full()
            .max_w(px(340.))
            .px(px(24.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .pb(px(4.))
                    .text_size(px(28.))
                    .line_height(px(34.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Pickle"),
            )
            .child(
                div()
                    .pb(px(8.))
                    .text_color(theme::color(theme::TEXT_MUTED))
                    .child(prompt),
            )
            .when(!waiting, |form| {
                form.child(input)
                    .when(is_apple, |form| {
                        form.child(field("apple-nonce", &self.apple_nonce))
                    })
                    .child(button)
            })
            .when(waiting, |form| {
                form.child(
                    div()
                        .text_size(theme::SMALL)
                        .line_height(theme::SMALL_LINE)
                        .text_color(theme::color(theme::TEXT_FAINT))
                        .child("If the browser does not return automatically, paste the redirect URL or code:"),
                )
                .child(field("kakao-code", &self.kakao_code))
                .child(
                    div()
                        .id("kakao-submit")
                        .debug_selector(|| "kakao-submit".into())
                        .w_full()
                        .h(px(46.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(theme::color(theme::CHROME))
                        .border_1()
                        .border_color(theme::color(theme::HAIRLINE))
                        .font_weight(FontWeight::MEDIUM)
                        .when(self.kakao_submitting, |button| button.opacity(0.5))
                        .when(!self.kakao_submitting, |button| button.cursor_pointer())
                        .child(if self.kakao_submitting {
                            "Signing in…"
                        } else {
                            "Complete sign-in"
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.submit_kakao_code(cx))),
                )
            });
        if matches!(self.step, Step::Phone { .. }) {
            form = form
                .child(
                    div()
                        .id("kakao")
                        .debug_selector(|| "kakao".into())
                        .w_full()
                        .h(px(50.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(theme::color(theme::CHROME))
                        .border_1()
                        .border_color(theme::color(theme::HAIRLINE))
                        .font_weight(FontWeight::MEDIUM)
                        .when(self.busy, |button| button.opacity(0.5))
                        .when(!self.busy, |button| button.cursor_pointer())
                        .child("Continue with Kakao")
                        .on_click(cx.listener(|this, _, _, cx| this.start_kakao(cx))),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("apple")
                                .debug_selector(|| "apple".into())
                                .flex_1()
                                .h(px(44.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(theme::color(theme::CHROME))
                                .border_1()
                                .border_color(theme::color(theme::HAIRLINE))
                                .text_size(theme::SMALL)
                                .font_weight(FontWeight::MEDIUM)
                                .when(self.busy, |button| button.opacity(0.5))
                                .when(!self.busy, |button| button.cursor_pointer())
                                .child("Apple token")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_apple(window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("token")
                                .debug_selector(|| "token".into())
                                .flex_1()
                                .h(px(44.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(theme::color(theme::CHROME))
                                .border_1()
                                .border_color(theme::color(theme::HAIRLINE))
                                .text_size(theme::SMALL)
                                .font_weight(FontWeight::MEDIUM)
                                .when(self.busy, |button| button.opacity(0.5))
                                .when(!self.busy, |button| button.cursor_pointer())
                                .child("Session token")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_token(window, cx);
                                })),
                        ),
                );
        }
        if let Some(error) = &self.error {
            form = form.child(
                div()
                    .text_color(theme::color(theme::DANGER))
                    .child(error.clone()),
            );
        }
        if matches!(
            self.step,
            Step::Code(_) | Step::Kakao | Step::Apple | Step::Token
        ) {
            form = form.child(
                div()
                    .id("another")
                    .debug_selector(|| "another".into())
                    .pt(px(4.))
                    .cursor_pointer()
                    .text_color(theme::color(theme::LINK))
                    .child(if matches!(self.step, Step::Code(_)) {
                        "Use another number"
                    } else {
                        "Back"
                    })
                    .on_click(
                        cx.listener(|this, _, window, cx| this.use_another_number(window, cx)),
                    ),
            );
        }
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::color(theme::PAGE))
            .text_color(theme::color(theme::TEXT))
            .font_family(theme::FONT)
            .text_size(theme::BODY)
            .line_height(theme::BODY_LINE)
            .child(form)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn kakao_phone_verification_returns_to_the_phone_form(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| LoginView::new(cx));
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.start_kakao(cx);
                view.kakao_phone_verification_required(0, window, cx);
                assert!(view.is_kakao_attempt(1));
                view.kakao_phone_verification_required(1, window, cx);
                assert!(matches!(
                    view.step,
                    Step::Phone {
                        verification_required: true
                    }
                ));
                assert!(!view.busy);
                assert!(view.error.is_none());
                assert!(view.focus_handle(cx).is_focused(window));
            });
        });
    }

    #[gpui::test]
    fn kakao_cancel_and_failure_leave_sms_usable(cx: &mut gpui::TestAppContext) {
        use std::{cell::RefCell, rc::Rc};
        let (view, cx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            LoginView::new(cx)
        });
        cx.simulate_resize(gpui::size(px(440.), px(700.)));
        let events = Rc::new(RefCell::new(Vec::new()));
        let observed = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                observed.borrow_mut().push(match event {
                    LoginEvent::StartKakao(_) => "kakao".to_owned(),
                    LoginEvent::CancelKakao => "cancel".to_owned(),
                    LoginEvent::CompleteKakao(code) => format!("complete:{code}"),
                    LoginEvent::RequestCode(phone) => phone.clone(),
                    LoginEvent::VerifyCode(code) => code.clone(),
                    LoginEvent::SignInApple {
                        identity_token,
                        nonce,
                    } => format!(
                        "apple:{}:{}",
                        identity_token,
                        nonce.as_deref().unwrap_or("")
                    ),
                    LoginEvent::SignInToken(tok) => format!("token:{tok}"),
                });
            })
            .detach();
        });
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.update(|window, cx| window.draw(cx).clear());
            let bounds = cx.debug_bounds(selector).expect(selector);
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        };
        click(cx, "kakao");
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |view, _| assert!(view.is_kakao_attempt(1)));
        click(cx, "another");
        click(cx, "kakao");
        view.update(cx, |view, cx| {
            assert!(!view.is_kakao_attempt(1));
            assert!(view.is_kakao_attempt(2));
            view.failed("Denied", cx);
            view.phone
                .update(cx, |input, cx| input.set_text("010-1234-5678", cx));
        });
        click(cx, "submit");
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.code_requested(window, cx);
                view.code
                    .update(cx, |input, cx| input.set_text("123456", cx));
            });
        });
        click(cx, "submit");
        assert_eq!(
            &*events.borrow(),
            &["kakao", "cancel", "kakao", "+821012345678", "123456"]
        );
    }

    #[gpui::test]
    fn kakao_paste_emits_complete_kakao(cx: &mut gpui::TestAppContext) {
        use std::{cell::RefCell, rc::Rc};
        let (view, cx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            LoginView::new(cx)
        });
        cx.simulate_resize(gpui::size(px(440.), px(700.)));
        let events = Rc::new(RefCell::new(Vec::new()));
        let observed = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let LoginEvent::CompleteKakao(value) = event {
                    observed.borrow_mut().push(value.clone());
                }
            })
            .detach();
        });
        view.update(cx, |view, cx| {
            view.start_kakao(cx);
            view.kakao_code.update(cx, |input, cx| {
                input.set_text(
                    "kakao41aae57a320049f89503212f8452b399://oauth/?code=xyz",
                    cx,
                );
            });
            view.submit_kakao_code(cx);
        });
        assert_eq!(
            &*events.borrow(),
            &["kakao41aae57a320049f89503212f8452b399://oauth/?code=xyz"]
        );
    }

    #[gpui::test]
    fn apple_and_token_steps_emit_events(cx: &mut gpui::TestAppContext) {
        use std::{cell::RefCell, rc::Rc};
        let (view, cx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            LoginView::new(cx)
        });
        cx.simulate_resize(gpui::size(px(440.), px(700.)));
        let events = Rc::new(RefCell::new(Vec::new()));
        let observed = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| match event {
                LoginEvent::SignInApple {
                    identity_token,
                    nonce,
                } => observed.borrow_mut().push(format!(
                    "apple:{}:{}",
                    identity_token,
                    nonce.as_deref().unwrap_or("")
                )),
                LoginEvent::SignInToken(tok) => observed.borrow_mut().push(format!("token:{tok}")),
                _ => {}
            })
            .detach();
        });
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.update(|window, cx| window.draw(cx).clear());
            let bounds = cx.debug_bounds(selector).expect(selector);
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        };

        click(cx, "apple");
        view.update(cx, |view, cx| {
            view.apple_token
                .update(cx, |i, cx| i.set_text("hdr.pay.sig", cx));
            view.apple_nonce
                .update(cx, |i, cx| i.set_text("nonce-1", cx));
        });
        click(cx, "submit");
        view.update(cx, |view, cx| view.failed("retry", cx));
        click(cx, "another");

        click(cx, "token");
        view.update(cx, |view, cx| {
            view.session_token
                .update(cx, |i, cx| i.set_text("ls_independent_1", cx));
        });
        click(cx, "submit");

        assert_eq!(
            &*events.borrow(),
            &["apple:hdr.pay.sig:nonce-1", "token:ls_independent_1"]
        );
    }

    #[test]
    fn local_numbers_become_korean_e164() {
        assert_eq!(
            normalize_phone("010-1234-5678").as_deref(),
            Some("+821012345678")
        );
        assert_eq!(
            normalize_phone(" +1 (415) 555-0132").as_deref(),
            Some("+14155550132")
        );
        assert_eq!(normalize_phone("1234"), None);
        assert_eq!(normalize_phone("12345678"), None);
    }
}
