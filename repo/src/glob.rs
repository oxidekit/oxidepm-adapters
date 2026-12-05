enum Token {
    Literal(char),
    One,
    Segment,
    Tree,
    Directories,
}

/// Match a whole Git path. One star and question mark stay within a component.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let mut chars = pattern.chars().peekable();
    let path: Vec<_> = path.chars().collect();
    let mut matched = vec![false; path.len() + 1];
    let mut next = matched.clone();
    matched[0] = true;
    while let Some(ch) = chars.next() {
        let token = match ch {
            '*' if chars.next_if_eq(&'*').is_some() => {
                if chars.next_if_eq(&'/').is_some() {
                    Token::Directories
                } else {
                    Token::Tree
                }
            }
            '*' => Token::Segment,
            '?' => Token::One,
            ch => Token::Literal(ch),
        };

        next[0] = matched[0] && matches!(token, Token::Segment | Token::Tree | Token::Directories);
        let mut at_directory_start = matched[0];
        for (i, &c) in path.iter().enumerate() {
            next[i + 1] = match token {
                Token::Literal(ch) => matched[i] && c == ch,
                Token::One => matched[i] && c != '/',
                Token::Segment => matched[i + 1] || c != '/' && next[i],
                Token::Tree => matched[i + 1] || next[i],
                Token::Directories => {
                    let found = matched[i + 1] || c == '/' && at_directory_start;
                    at_directory_start |= matched[i + 1];
                    found
                }
            };
        }
        std::mem::swap(&mut matched, &mut next);
    }
    matched[path.len()]
}
