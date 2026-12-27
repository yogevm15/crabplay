/// What came of asking at an address that the user added: `T` is who answers.
#[derive(Debug, Clone)]
pub struct Answer<T> {
    last: Option<T>,
    /// How often in a row nobody did.
    missed: u32,
}

impl<T> Default for Answer<T> {
    fn default() -> Answer<T> {
        Answer {
            last: None,
            missed: 0,
        }
    }
}

impl<T> Answer<T> {
    /// Takes the next one: `None` if nobody answered.
    pub fn update(&mut self, answer: Option<T>) {
        self.missed = match answer {
            Some(_) => 0,
            None => self.missed + 1,
        };
        self.last = answer.or(self.last.take());
    }

    /// Who answered last, if anybody ever did.
    pub fn last(&self) -> Option<&T> {
        self.last.as_ref()
    }

    /// Somebody answered, and did so the last time.
    pub fn is_settled(&self) -> bool {
        self.last.is_some() && self.missed == 0
    }

    /// A single answer gets lost now and then.
    pub fn is_away(&self) -> bool {
        self.missed > u32::from(self.last.is_some())
    }
}
