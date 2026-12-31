use html5ever::tokenizer::{
    BufferQueue, EndTag, StartTag, TagToken, Token, TokenSink, TokenSinkResult,
    Tokenizer,
};
use std::cell::RefCell;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReviewForm {
    pub action: String,
    pub fields: Vec<(String, String)>,
}

#[derive(Default)]
struct Forms {
    current: RefCell<Option<ReviewForm>>,
    review: RefCell<Option<ReviewForm>>,
}

impl TokenSink for Forms {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        if let TagToken(tag) = token {
            let attr = |name: &str| {
                tag.attrs
                    .iter()
                    .find(|a| a.name.local.as_ref() == name)
                    .map(|a| a.value.as_ref())
            };
            match (tag.kind, tag.name.as_ref()) {
                (StartTag, "form") if attr("method") == Some("post") => {
                    self.current.replace(attr("action").map(|action| {
                        ReviewForm {
                            action: action.to_owned(),
                            fields: Vec::new(),
                        }
                    }));
                }
                (StartTag, "input") if attr("type") == Some("hidden") => {
                    if let (Some(form), Some(name)) =
                        (self.current.borrow_mut().as_mut(), attr("name"))
                    {
                        form.fields.push((
                            name.to_owned(),
                            attr("value").unwrap_or_default().to_owned(),
                        ));
                    }
                }
                (EndTag, "form") => {
                    if let Some(form) = self.current.take()
                        && form
                            .fields
                            .iter()
                            .any(|(k, _)| k == "snapshot_version")
                    {
                        self.review.replace(Some(form));
                    }
                }
                _ => {}
            }
        }
        TokenSinkResult::Continue
    }
}

pub(super) fn parse(path: &str, html: &str) -> Option<ReviewForm> {
    if !html.contains("snapshot_version")
        || !(html.contains("id=\"edit-review\"")
            || html.contains("id=\"draw-allocator\""))
    {
        return None;
    }
    let input = BufferQueue::default();
    input.push_back(html.into());
    let tokenizer = Tokenizer::new(Forms::default(), Default::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer
        .sink
        .review
        .into_inner()
        .filter(|form| form.action.split('?').next() == path.split('?').next())
}
