use super::SqliteStore;
use crate::error::ApiResult;
use crate::store::ThrottleStore;

impl ThrottleStore for SqliteStore {
    async fn throttle_take(&self, key: &str, max: u32) -> ApiResult<bool> {
        Ok(self.throttle.take(key, max))
    }

    async fn throttle_give_back(&self, key: &str) -> ApiResult<()> {
        self.throttle.give_back(key);
        Ok(())
    }
}
