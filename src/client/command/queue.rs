use std::sync::Arc;
use tokio::sync::mpsc::error::{SendError, TrySendError};
use tokio::sync::mpsc::{OwnedPermit, Sender};
use crate::client::command::Command;
use crate::client::command::executor::Executor;
use crate::client::command::registry::CommandRegistry;

/// Where commands are accepted for the executor. Each command is listed in the registry as it is
/// accepted, before it reaches a lane, so its ID can be looked up straight away.
#[derive(Clone, Debug)]
pub struct CommandQueue {
    sender: Sender<Box<dyn Command>>,
    registry: Arc<CommandRegistry>,
    lane_count: usize,
}

/// Room for one command in the queue, held until a command is sent or it is dropped.
pub struct CommandSlot {
    permit: OwnedPermit<Box<dyn Command>>,
    registry: Arc<CommandRegistry>,
    lane_count: usize,
}

impl CommandSlot {
    /// Lists and queues the command, and returns its ID.
    pub fn send(self, command: Box<dyn Command>) -> u128 {
        let command_id = command.id();
        // listed first, so the executor finds it when it changes the command's state
        let queue = Executor::queue_position(&command.lane(), self.lane_count);
        self.registry.register(command.as_ref(), queue, false);
        self.permit.send(command);
        command_id
    }
}

impl CommandQueue {
    /// `lane_count` is the number of lanes the executor runs, to work out which a command runs on.
    pub fn new(sender: Sender<Box<dyn Command>>, registry: Arc<CommandRegistry>, lane_count: usize) -> Self {
        Self { sender, registry, lane_count }
    }

    pub fn registry(&self) -> &Arc<CommandRegistry> {
        &self.registry
    }

    /// Waits for room in the queue. Fails if the executor has stopped.
    pub async fn reserve(&self) -> Result<CommandSlot, SendError<()>> {
        let permit = self.sender.clone().reserve_owned().await.map_err(|_| SendError(()))?;
        Ok(CommandSlot { permit, registry: self.registry.clone(), lane_count: self.lane_count })
    }

    /// Takes room in the queue if there is some now.
    pub fn try_reserve(&self) -> Result<CommandSlot, TrySendError<()>> {
        let permit = self.sender.clone().try_reserve_owned().map_err(|e| match e {
            TrySendError::Full(_) => TrySendError::Full(()),
            TrySendError::Closed(_) => TrySendError::Closed(()),
        })?;
        Ok(CommandSlot { permit, registry: self.registry.clone(), lane_count: self.lane_count })
    }

    /// Waits for room, then lists and queues the command. Returns its ID.
    pub async fn send(&self, command: Box<dyn Command>) -> Result<u128, SendError<Box<dyn Command>>> {
        match self.reserve().await {
            Ok(slot) => Ok(slot.send(command)),
            Err(_) => Err(SendError(command)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::sync::mpsc::channel;
    use crate::client::command::{CommandContext, CommandLane};
    use crate::client::command::command_details::{CommandQueuePosition, QueueType};
    use crate::client::command::error::CommandError;

    struct TestCommand(u128);

    #[async_trait]
    impl Command for TestCommand {
        async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
        fn lane(&self) -> CommandLane { CommandLane::Bulk }
    }

    #[tokio::test]
    async fn test_sent_commands_are_listed_before_they_are_received() {
        let (sender, mut receiver) = channel(1);
        let queue = CommandQueue::new(sender, Arc::new(CommandRegistry::new(10)), 4);
        assert_eq!(queue.send(Box::new(TestCommand(7))).await.unwrap(), 7);
        let queued = CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 };
        assert_eq!(queue.registry().get(7).unwrap().queue(), &queued);
        assert_eq!(receiver.recv().await.unwrap().id(), 7);
    }

    #[tokio::test]
    async fn test_commands_are_listed_while_the_queue_is_full() {
        let (sender, mut receiver) = channel(1);
        let queue = CommandQueue::new(sender, Arc::new(CommandRegistry::new(10)), 4);
        queue.send(Box::new(TestCommand(1))).await.unwrap();
        assert!(matches!(queue.try_reserve(), Err(TrySendError::Full(()))));
        // nothing is listed for a command that was not accepted
        assert_eq!(queue.registry().count(), 1);
        receiver.recv().await.unwrap();
        queue.try_reserve().unwrap().send(Box::new(TestCommand(2)));
        assert_eq!(queue.registry().count(), 2);
    }

    #[tokio::test]
    async fn test_nothing_is_listed_once_the_executor_has_stopped() {
        let (sender, receiver) = channel(1);
        let queue = CommandQueue::new(sender, Arc::new(CommandRegistry::new(10)), 4);
        drop(receiver);
        assert!(queue.send(Box::new(TestCommand(1))).await.is_err());
        assert!(matches!(queue.try_reserve(), Err(TrySendError::Closed(()))));
        assert_eq!(queue.registry().count(), 0);
    }
}
