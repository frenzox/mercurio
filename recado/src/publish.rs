//! `recado pub`.

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use mercurio_client::Bytes;
use mercurio_client::{MessageProperties, MqttClient, QoS};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::common::{ConnectionArgs, WillArgs, qos_level, stop_signal};
use crate::failure::Failure;

#[derive(Args, Debug)]
pub struct PubArgs {
    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// Topic to publish to
    #[arg(short = 't', long)]
    topic: String,

    /// Message payload, as text; without it or -f, standard input is
    /// published as it is, binary or not
    #[arg(short = 'm', long)]
    message: Option<String>,

    /// Publish the contents of this file, binary or not
    #[arg(short = 'f', long, value_name = "PATH", conflicts_with = "message")]
    file: Option<PathBuf>,

    /// Publish each line of standard input as its own message, as it
    /// comes, on one connection; empty lines are skipped
    #[arg(short = 'l', long, conflicts_with_all = ["message", "file"])]
    line: bool,

    /// QoS level (0, 1, or 2)
    #[arg(short = 'q', long, default_value = "0", value_parser = qos_level)]
    qos: QoS,

    /// Retain the message on the broker
    #[arg(short = 'r', long)]
    retain: bool,

    #[command(flatten)]
    properties: PropertyArgs,

    #[command(flatten)]
    will: WillArgs,
}

/// MQTT 5 properties of a published message.
#[derive(Args, Debug)]
struct PropertyArgs {
    /// Content type of the payload, such as a MIME type
    #[arg(long)]
    content_type: Option<String>,

    /// Topic a reply should be published to
    #[arg(long)]
    response_topic: Option<String>,

    /// Data that ties a reply to its request, as text
    #[arg(long)]
    correlation_data: Option<String>,

    /// Correlation data as bytes, in hex, such as 00ff7a
    #[arg(long, value_name = "HEX", value_parser = parse_hex, conflicts_with = "correlation_data")]
    correlation_data_hex: Option<Bytes>,

    /// Seconds the broker keeps the message for subscribers yet to get it
    #[arg(long)]
    message_expiry: Option<u32>,

    /// Mark the payload as UTF-8 text
    #[arg(long)]
    utf8: bool,

    /// User property as key=value (can be specified multiple times)
    #[arg(long = "user-property", value_parser = parse_user_property)]
    user_properties: Vec<(String, String)>,
}

impl From<PropertyArgs> for MessageProperties {
    fn from(args: PropertyArgs) -> Self {
        let mut properties = MessageProperties::default().payload_is_utf8(args.utf8);
        properties.message_expiry = args.message_expiry;
        properties.content_type = args.content_type;
        properties.response_topic = args.response_topic;
        properties.correlation_data = args
            .correlation_data
            .map(Bytes::from)
            .or(args.correlation_data_hex);
        properties.user_properties = args.user_properties;
        properties
    }
}

fn parse_hex(value: &str) -> Result<Bytes, String> {
    let wrong = || format!("`{value}` isn't bytes in hex, two digits each");
    if !value.len().is_multiple_of(2) || !value.is_ascii() {
        return Err(wrong());
    }
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).map_err(|_| wrong()))
        .collect::<Result<Vec<u8>, _>>()
        .map(Bytes::from)
}

fn parse_user_property(value: &str) -> Result<(String, String), String> {
    value
        .split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| format!("expected key=value, got `{value}`"))
}

pub async fn run(mut args: PubArgs) -> Result<(), Failure> {
    // Ask for the password before reading standard input so `-u` prompting
    // does not wait on piped or streaming stdin.
    args.connection
        .connect
        .ask_password()
        .map_err(|e| Failure::Usage(format!("can't read a password: {e}")))?;

    let payload = match (args.message.take(), &args.file) {
        _ if args.line => None,
        (Some(message), _) => Some(Bytes::from(message)),
        (None, Some(path)) => Some(
            std::fs::read(path)
                .map(Bytes::from)
                .map_err(|e| Failure::Usage(format!("can't read {}: {e}", path.display())))?,
        ),
        (None, None) => {
            let mut buffer = Vec::new();
            let mut stdin = tokio::io::stdin();
            tokio::select! {
                _ = stop_signal() => return Ok(()),
                res = stdin.read_to_end(&mut buffer) => {
                    res?;
                }
            }
            Some(Bytes::from(buffer))
        }
    };

    // Connect to broker
    let options = args.will.apply(args.connection.to_connect_options()?);
    let client = MqttClient::connect(options).await?;

    let properties = MessageProperties::from(args.properties);
    let publish = |payload: Bytes| {
        client.publish_with_properties(
            &args.topic,
            payload,
            args.qos,
            args.retain,
            properties.clone(),
        )
    };
    let outcome: Result<(), Failure> = match payload {
        Some(payload) => publish(payload).await.map_err(Failure::from),
        None => {
            let mut stdin = BufReader::new(tokio::io::stdin());
            let mut line = Vec::new();
            let stop = stop_signal();
            tokio::pin!(stop);
            loop {
                let read = tokio::select! {
                    _ = &mut stop => break Ok(()),
                    res = stdin.read_until(b'\n', &mut line) => res,
                };
                match read {
                    Ok(0) => break Ok(()),
                    Ok(_) => {
                        let text = line.strip_suffix(b"\n").unwrap_or(&line);
                        let text = text.strip_suffix(b"\r").unwrap_or(text);
                        if !text.is_empty() {
                            if let Err(err) = publish(Bytes::copy_from_slice(text)).await {
                                break Err(err.into());
                            }
                        }
                        line.clear();
                    }
                    Err(e) => break Err(e.into()),
                }
            }
        }
    };

    // Disconnect gracefully so interrupts do not fire the will
    let disconnect = tokio::time::timeout(Duration::from_secs(1), client.disconnect()).await;
    outcome?;
    if let Ok(Err(e)) = disconnect {
        return Err(e.into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use mercurio_client::Bytes;
    use mercurio_client::MessageProperties;

    use super::PropertyArgs;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        properties: PropertyArgs,
    }

    fn correlation(args: &[&str]) -> Result<Option<Bytes>, clap::Error> {
        Cli::try_parse_from(std::iter::once("recado").chain(args.iter().copied()))
            .map(|cli| MessageProperties::from(cli.properties).correlation_data)
    }

    #[test]
    fn correlation_data_is_text_or_hex() {
        assert_eq!(
            correlation(&["--correlation-data", "42"]).unwrap(),
            Some(Bytes::from_static(b"42"))
        );
        assert_eq!(
            correlation(&["--correlation-data-hex", "00fF7a"]).unwrap(),
            Some(Bytes::from_static(&[0x00, 0xff, 0x7a]))
        );
        for wrong in ["0", "zz", "0x00"] {
            assert!(
                correlation(&["--correlation-data-hex", wrong]).is_err(),
                "{wrong}"
            );
        }
        let both = ["--correlation-data", "a", "--correlation-data-hex", "00"];
        assert!(correlation(&both).is_err());
    }
}
