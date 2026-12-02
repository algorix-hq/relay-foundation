use futures_core::future::BoxFuture;
use relay_protocol::Tool;

pub trait ToolSource {
    type Error;

    fn tools(&self) -> BoxFuture<'_, Result<Vec<Tool>, Self::Error>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
}

pub trait SkillSource {
    type Error;

    fn skills(&self) -> BoxFuture<'_, Result<Vec<Skill>, Self::Error>>;

    fn load<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<String>, Self::Error>>;
}
