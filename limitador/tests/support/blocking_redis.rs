use r2d2::{ManageConnection, Pool};
use redis::{Client, Connection, ConnectionLike, RedisError};
use std::time::Duration;

pub struct RedisManager(Client);

impl ManageConnection for RedisManager {
    type Connection = Connection;
    type Error = RedisError;

    fn connect(&self) -> Result<Connection, RedisError> {
        self.0.get_connection()
    }

    fn is_valid(&self, connection: &mut Connection) -> Result<(), RedisError> {
        redis::cmd("PING").query(connection)
    }

    fn has_broken(&self, connection: &mut Connection) -> bool {
        !connection.is_open()
    }
}

pub fn pool() -> Pool<RedisManager> {
    let client = Client::open("redis://127.0.0.1:6379").unwrap();
    Pool::builder()
        .connection_timeout(Duration::from_secs(3))
        .max_size(20)
        .build(RedisManager(client))
        .expect("We need a Redis running locally")
}
