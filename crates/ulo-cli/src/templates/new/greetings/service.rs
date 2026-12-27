use ulo::injectable;

/// Builds the greeting the feature's handlers answer with. Injected as `Dep<GreetingsService>`.
#[injectable]
pub struct GreetingsService;

impl GreetingsService {
    pub fn greet(&self, name: &str) -> String {
        format!("Hello, {name}!")
    }
}

#[cfg(test)]
mod tests {
    use super::GreetingsService;

    #[test]
    fn greets_by_name() {
        assert_eq!(GreetingsService.greet("Ada"), "Hello, Ada!");
    }
}
