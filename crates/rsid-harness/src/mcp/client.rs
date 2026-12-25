//! #1383: the transport seam of the MCP bridge; a trait object, so one more transport is one more impl.

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::stdio::{McpError, McpToolCallOutput, McpToolInfo};

pub type Connected = (Box<dyn McpClient>, Vec<McpToolInfo>);

/// #1383: an error from list_tools or call_tool leaves the client dead, so the next call reconnects.
#[async_trait]
pub trait McpClient: Send {
    async fn list_tools(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpToolInfo>, McpError>;

    async fn call_tool(
        &mut self,
        name: &str,
        arguments: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<McpToolCallOutput, McpError>;

    async fn reconnect(&self, cancel: &CancellationToken) -> Result<Connected, McpError>;

    fn is_dead(&mut self) -> bool;

    fn take_tools_changed(&self) -> bool;

    fn instructions(&self) -> Option<String>;

    async fn terminate(&mut self) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    #[async_trait]
    impl McpClient for Echo {
        async fn list_tools(
            &mut self,
            _cancel: &CancellationToken,
        ) -> Result<Vec<McpToolInfo>, McpError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &mut self,
            name: &str,
            _arguments: Option<Value>,
            _cancel: &CancellationToken,
        ) -> Result<McpToolCallOutput, McpError> {
            Ok(McpToolCallOutput {
                is_error: false,
                text: name.to_string(),
                structured_content: None,
            })
        }

        async fn reconnect(&self, _cancel: &CancellationToken) -> Result<Connected, McpError> {
            Ok((Box::new(Echo), Vec::new()))
        }

        fn is_dead(&mut self) -> bool {
            false
        }

        fn take_tools_changed(&self) -> bool {
            false
        }

        fn instructions(&self) -> Option<String> {
            None
        }

        async fn terminate(&mut self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn a_boxed_client_lists_calls_and_reconnects_through_the_trait() {
        let (mut client, tools) = Echo
            .reconnect(&CancellationToken::new())
            .await
            .expect("reconnect");
        assert!(tools.is_empty());
        let cancel = CancellationToken::new();
        let output = client.call_tool("echo", None, &cancel).await.expect("call");
        assert_eq!(output.text, "echo");
        assert!(!client.is_dead() && !client.take_tools_changed());
        assert!(client.terminate().await);
    }
}
