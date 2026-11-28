use redis::{AsyncCommands, Client, Script, aio::ConnectionManager};

use crate::error::{AppError, HttpResult};

pub async fn build_redis(info: redis::ConnectionInfo) -> HttpResult<ConnectionManager> {
    let client = Client::open(info).map_err(AppError::from)?;

    client
        .get_connection_manager()
        .await
        .map_err(AppError::from)
}

pub async fn ping(redis: &mut ConnectionManager) -> HttpResult<()> {
    redis.ping().await.map_err(AppError::from)
}

pub async fn increment_window(
    redis: &mut ConnectionManager,
    key: &str,
    window_seconds: u64,
) -> HttpResult<u64> {
    // Redis executes the script atomically. If EXPIRE cannot be applied to a
    // newly-created key, delete the counter before returning the script error
    // so a failed rate-limit window cannot become permanent.
    let script = Script::new(
        r#"
        local count = redis.call('INCR', KEYS[1])
        if count == 1 then
            local expiry_set = redis.pcall('EXPIRE', KEYS[1], ARGV[1])
            if type(expiry_set) == 'table' or expiry_set ~= 1 then
                redis.call('DEL', KEYS[1])
                return redis.error_reply('failed to set rate-limit expiry')
            end
        end
        return count
        "#,
    );

    script
        .key(key)
        .arg(window_seconds as i64)
        .invoke_async(redis)
        .await
        .map_err(AppError::from)
}
