//! Firebase Cloud Messaging: push notifications.

use std::collections::BTreeMap;

use laravel::event::Event;
use laravel::notification;
use laravel::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{FirebaseError, Result};
use crate::project::{Project, segment};

/// How many messages are sent at once.
const CONCURRENCY: usize = 50;

/// Firebase Cloud Messaging, from `Inject<Messaging>` or [`Project::messaging`].
#[derive(Clone)]
pub struct Messaging {
    project: Project,
}

/// A push notification.
///
/// ```
/// use firebase::Message;
///
/// let message = Message::new()
///     .notification("Order shipped", "It arrives on Friday.")
///     .data("order_id", "42");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    target: Option<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notification: Option<Notification>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    data: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    android: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    apns: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    webpush: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fcm_options: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Target {
    Token(String),
    Topic(String),
    Condition(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Notification {
    title: String,
    body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<String>,
}

impl Message {
    /// A message without a target, for [`Messaging::send_to_tokens`] or the [`Fcm`] channel.
    pub fn new() -> Self {
        Self::default()
    }

    /// A message to one device.
    pub fn to_token(token: impl Into<String>) -> Self {
        Self {
            target: Some(Target::Token(token.into())),
            ..Self::default()
        }
    }

    /// A message to everyone subscribed to a topic, such as `news`.
    pub fn to_topic(topic: impl Into<String>) -> Self {
        Self {
            target: Some(Target::Topic(topic.into())),
            ..Self::default()
        }
    }

    /// A message to a mix of topics, such as `'news' in topics && 'sport' in topics`.
    pub fn to_condition(condition: impl Into<String>) -> Self {
        Self {
            target: Some(Target::Condition(condition.into())),
            ..Self::default()
        }
    }

    /// Show a notification.
    pub fn notification(mut self, title: impl Into<String>, body: impl Into<String>) -> Self {
        let image = self
            .notification
            .and_then(|notification| notification.image);

        self.notification = Some(Notification {
            title: title.into(),
            body: body.into(),
            image,
        });
        self
    }

    /// Show an image with the notification. Call it after [`notification`](Self::notification).
    pub fn image(mut self, url: impl Into<String>) -> Self {
        if let Some(notification) = &mut self.notification {
            notification.image = Some(url.into());
        }

        self
    }

    /// Pass a value to the app.
    pub fn data(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.data.insert(key.into(), value.into());
        self
    }

    /// Set Firebase's `AndroidConfig`, such as `json!({ "priority": "high" })`.
    pub fn android(mut self, config: Value) -> Self {
        self.android = Some(config);
        self
    }

    /// Set Firebase's `ApnsConfig`, such as `json!({ "payload": { "aps": { "badge": 1 } } })`.
    pub fn apns(mut self, config: Value) -> Self {
        self.apns = Some(config);
        self
    }

    /// Set Firebase's `WebpushConfig`, such as `json!({ "fcm_options": { "link": url } })`.
    pub fn webpush(mut self, config: Value) -> Self {
        self.webpush = Some(config);
        self
    }

    /// Label the message in Firebase's reports.
    pub fn analytics_label(mut self, label: &str) -> Self {
        self.fcm_options = Some(json!({ "analytics_label": label }));
        self
    }
}

/// What became of each message sent together.
#[derive(Debug)]
pub struct SendReport {
    /// Each target, and its message's ID or the error, in the order they were sent.
    pub results: Vec<(String, Result<String>)>,
}

impl SendReport {
    /// How many messages Firebase accepted.
    pub fn success_count(&self) -> usize {
        self.results
            .iter()
            .filter(|(_, result)| result.is_ok())
            .count()
    }

    /// How many messages Firebase refused.
    pub fn failure_count(&self) -> usize {
        self.results.len() - self.success_count()
    }

    /// The tokens of apps that were uninstalled. Delete them.
    ///
    /// Tokens of another Firebase project (`SENDER_ID_MISMATCH`) aren't among them, because with the
    /// wrong credentials that's every token.
    pub fn unregistered_tokens(&self) -> Vec<String> {
        self.results
            .iter()
            .filter(|(_, result)| is_unregistered(result))
            .map(|(token, _)| token.clone())
            .collect()
    }
}

fn is_unregistered(result: &Result<String>) -> bool {
    result
        .as_ref()
        .is_err_and(|error| error.code() == Some("UNREGISTERED"))
}

/// Whether Firebase refused a message for good, by the same statuses as Laravel's queue.
fn is_refused(error: &FirebaseError) -> bool {
    error.api().is_some_and(|error| {
        (400..500).contains(&error.status) && !matches!(error.status, 408 | 409 | 429)
    })
}

impl Messaging {
    pub(crate) fn new(project: Project) -> Self {
        Self { project }
    }

    /// Send a message, returning its ID.
    pub async fn send(&self, message: &Message) -> Result<String> {
        self.deliver(message, false).await
    }

    /// Have Firebase check a message without sending it.
    pub async fn validate(&self, message: &Message) -> Result<()> {
        self.deliver(message, true).await?;

        Ok(())
    }

    async fn deliver(&self, message: &Message, validate_only: bool) -> Result<String> {
        #[derive(Deserialize)]
        struct Sent {
            name: String,
        }

        if message.target.is_none() {
            return Err(FirebaseError::InvalidArgument(
                "the Firebase message has no token, topic or condition".to_owned(),
            ));
        }

        let url = format!(
            "https://fcm.googleapis.com/v1/projects/{}/messages:send",
            segment(self.project.id().await?)?,
        );
        let body = json!({ "message": message, "validate_only": validate_only });
        let sent: Sent = self
            .project
            .json(self.project.http().post(url).json(body), None)
            .await?;

        Ok(sent.name)
    }

    /// Send several messages. One that fails doesn't stop the others.
    pub async fn send_all(&self, messages: Vec<Message>) -> SendReport {
        let results = stream::iter(messages)
            .map(async |message| {
                let result = self.send(&message).await;

                let target = match message.target {
                    Some(
                        Target::Token(target) | Target::Topic(target) | Target::Condition(target),
                    ) => target,
                    None => String::new(),
                };

                (target, result)
            })
            .buffered(CONCURRENCY)
            .collect()
            .await;

        SendReport { results }
    }

    /// Send one message to several devices.
    pub async fn send_to_tokens<S: AsRef<str>>(
        &self,
        message: &Message,
        tokens: &[S],
    ) -> SendReport {
        let messages = tokens
            .iter()
            .map(|token| Message {
                target: Some(Target::Token(token.as_ref().to_owned())),
                ..message.clone()
            })
            .collect();

        self.send_all(messages).await
    }

    /// Subscribe up to 1,000 devices to a topic. Returns the tokens that failed, and why.
    pub async fn subscribe_to_topic<S: AsRef<str>>(
        &self,
        topic: &str,
        tokens: &[S],
    ) -> Result<Vec<(String, String)>> {
        self.change_topic("batchAdd", topic, tokens).await
    }

    /// Unsubscribe up to 1,000 devices from a topic. Returns the tokens that failed, and why.
    pub async fn unsubscribe_from_topic<S: AsRef<str>>(
        &self,
        topic: &str,
        tokens: &[S],
    ) -> Result<Vec<(String, String)>> {
        self.change_topic("batchRemove", topic, tokens).await
    }

    async fn change_topic<S: AsRef<str>>(
        &self,
        method: &str,
        topic: &str,
        tokens: &[S],
    ) -> Result<Vec<(String, String)>> {
        #[derive(Deserialize)]
        struct Changed {
            #[serde(default)]
            results: Vec<Outcome>,
        }

        #[derive(Deserialize)]
        struct Outcome {
            error: Option<String>,
        }

        let tokens: Vec<_> = tokens.iter().map(AsRef::as_ref).collect();
        let topic = topic.trim_start_matches("/topics/");

        let request = self
            .project
            .http()
            .post(format!("https://iid.googleapis.com/iid/v1:{method}"))
            .header("access_token_auth", "true")
            .json(json!({ "to": format!("/topics/{topic}"), "registration_tokens": tokens }));
        let changed: Changed = self.project.json(request, None).await?;

        Ok(tokens
            .into_iter()
            .zip(changed.results)
            .filter_map(|(token, outcome)| Some((token.to_owned(), outcome.error?)))
            .collect())
    }

    /// The topics a device is subscribed to.
    pub async fn topics(&self, token: &str) -> Result<Vec<String>> {
        let request = self
            .project
            .http()
            .get(format!(
                "https://iid.googleapis.com/iid/info/{}",
                segment(token)?
            ))
            .query([("details", "true")])
            .header("access_token_auth", "true");
        let instance: Value = self.project.json(request, None).await?;

        Ok(instance["rel"]["topics"]
            .as_object()
            .map(|topics| topics.keys().cloned().collect())
            .unwrap_or_default())
    }
}

/// Dispatched when the [`Fcm`] channel finds tokens of uninstalled apps. Listen to it to delete
/// them.
#[derive(Debug, Clone, Event)]
pub struct TokensUnregistered {
    /// The tokens.
    pub tokens: Vec<String>,
}

/// The notification channel for push notifications. Its route is the notifiable's tokens.
///
/// ```ignore
/// #[notification]
/// impl OrderShipped {
///     #[via(Fcm)]
///     fn push(&self, _user: &User) -> Message {
///         Message::new().notification("Order shipped", "It arrives on Friday.")
///     }
/// }
///
/// impl Receives<Fcm> for User {
///     fn route(&self) -> Option<Vec<String>> {
///         Some(self.fcm_tokens.clone())
///     }
/// }
/// ```
#[derive(Clone, Copy)]
pub struct Fcm;

#[notification::channel(name = "fcm")]
impl Fcm {
    async fn send(tokens: Vec<String>, message: Message) -> laravel::Result<()> {
        let messaging = laravel::resolve::<Messaging>().await?;
        let report = messaging.send_to_tokens(&message, &tokens).await;

        let unregistered = report.unregistered_tokens();

        if !unregistered.is_empty() {
            let event = TokensUnregistered {
                tokens: unregistered,
            };

            // A listener that fails mustn't make the queue send the message again...
            if let Err(error) = event.dispatch().await {
                laravel::report(error);
            }
        }

        let delivered = report.success_count() > 0;
        let errors = report
            .results
            .into_iter()
            .filter(|(_, result)| !is_unregistered(result))
            .filter_map(|(_, result)| result.err());

        // Nor may one device's failure, once another device got it...
        if delivered {
            for error in errors {
                tracing::warn!(%error, "A push notification couldn't be sent to a device");
            }

            return Ok(());
        }

        // The queue doesn't retry a refusal, so return one only when nothing else went wrong...
        match errors.min_by_key(is_refused) {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
}
