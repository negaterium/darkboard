//! Small expression evaluator used by the dashboard calculator panel.

pub fn evaluate(expression: &str) -> Result<f64, &'static str> {
    if expression.trim().is_empty() {
        return Err("Enter an expression");
    }

    let mut parser = Parser {
        characters: expression.chars().collect(),
        position: 0,
    };
    let value = parser.parse_sum()?;
    parser.skip_whitespace();
    if parser.position != parser.characters.len() {
        return Err("Check the expression");
    }
    if !value.is_finite() {
        return Err("Result is outside the supported range");
    }
    Ok(value)
}

pub fn format_result(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.abs() >= 1_000_000_000_000.0 || value.abs() < 0.00000001 {
        let scientific = format!("{value:.8e}");
        let Some((mantissa, exponent)) = scientific.split_once('e') else {
            return scientific;
        };
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{mantissa}e{}", exponent.parse::<i32>().unwrap_or(0));
    }

    let mut formatted = format!("{value:.10}");
    while formatted.ends_with('0') {
        formatted.pop();
    }
    if formatted.ends_with('.') {
        formatted.pop();
    }
    formatted
}

struct Parser {
    characters: Vec<char>,
    position: usize,
}

impl Parser {
    fn parse_sum(&mut self) -> Result<f64, &'static str> {
        let mut value = self.parse_product()?;
        loop {
            self.skip_whitespace();
            if self.eat('+') {
                value += self.parse_product()?;
            } else if self.eat('-') || self.eat('−') {
                value -= self.parse_product()?;
            } else {
                return Ok(value);
            }
            if !value.is_finite() {
                return Err("Result is outside the supported range");
            }
        }
    }

    fn parse_product(&mut self) -> Result<f64, &'static str> {
        let mut value = self.parse_unary()?;
        loop {
            self.skip_whitespace();
            if self.eat('*') || self.eat('×') {
                value *= self.parse_unary()?;
            } else if self.eat('/') || self.eat('÷') {
                let divisor = self.parse_unary()?;
                if divisor == 0.0 {
                    return Err("Cannot divide by zero");
                }
                value /= divisor;
            } else {
                return Ok(value);
            }
            if !value.is_finite() {
                return Err("Result is outside the supported range");
            }
        }
    }

    fn parse_unary(&mut self) -> Result<f64, &'static str> {
        self.skip_whitespace();
        if self.eat('+') {
            self.parse_unary()
        } else if self.eat('-') || self.eat('−') {
            Ok(-self.parse_unary()?)
        } else {
            self.parse_percent()
        }
    }

    fn parse_percent(&mut self) -> Result<f64, &'static str> {
        let mut value = self.parse_primary()?;
        loop {
            self.skip_whitespace();
            if !self.eat('%') {
                return Ok(value);
            }
            value /= 100.0;
        }
    }

    fn parse_primary(&mut self) -> Result<f64, &'static str> {
        self.skip_whitespace();
        if self.eat('(') {
            let value = self.parse_sum()?;
            self.skip_whitespace();
            if !self.eat(')') {
                return Err("Close the parenthesis");
            }
            return Ok(value);
        }

        let start = self.position;
        let mut has_digit = false;
        let mut has_decimal = false;
        while let Some(character) = self.peek() {
            if character.is_ascii_digit() {
                has_digit = true;
                self.position += 1;
            } else if character == '.' && !has_decimal {
                has_decimal = true;
                self.position += 1;
            } else {
                break;
            }
        }
        if !has_digit {
            return Err("Enter a number");
        }

        if matches!(self.peek(), Some('e' | 'E')) {
            self.position += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.position += 1;
            }
            let exponent_start = self.position;
            while self.peek().is_some_and(|character| character.is_ascii_digit()) {
                self.position += 1;
            }
            if self.position == exponent_start {
                return Err("Complete the exponent");
            }
        }

        let number: String = self.characters[start..self.position].iter().collect();
        number.parse().map_err(|_| "Check the number")
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.position += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.characters.get(self.position).copied()
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.position += 1;
            true
        } else {
            false
        }
    }
}

pub fn append_calculator_key(expression: &str, key: &str) -> Option<String> {
    let is_digit = key.len() == 1 && key.as_bytes()[0].is_ascii_digit();
    let mut next = expression.to_string();
    if is_digit {
        if next == "0" {
            next.clear();
        } else if next == "−0" || next == "-0" {
            next.pop();
        }
        next.push_str(key);
    } else if key == "." {
        let current_number = next
            .rsplit(|character: char| !character.is_ascii_digit() && character != '.')
            .next()
            .unwrap_or_default();
        if current_number.contains('.') {
            return None;
        }
        if next.is_empty()
            || next.chars().last().is_some_and(|character| {
                matches!(character, '+' | '-' | '−' | '*' | '×' | '/' | '÷' | '(')
            })
        {
            next.push('0');
        }
        next.push('.');
    } else if matches!(key, "+" | "-" | "−" | "*" | "×" | "/" | "÷") {
        if next.is_empty() {
            if matches!(key, "-" | "−") {
                next.push('−');
            } else {
                return None;
            }
        } else if let Some(last) = next.chars().last()
            && matches!(last, '+' | '-' | '−' | '*' | '×' | '/' | '÷')
        {
            if next.chars().count() == 1 {
                if matches!(key, "-" | "−") {
                    next.push('−');
                } else {
                    return None;
                }
            } else {
                next.pop();
                next.push_str(key);
            }
        } else {
            next.push_str(key);
        }
    } else if key == "percent" {
        if next
            .chars()
            .last()
            .is_some_and(|character| character.is_ascii_digit() || character == ')')
        {
            next.push('%');
        } else {
            return None;
        }
    } else {
        return None;
    }
    Some(next)
}

pub fn toggle_calculator_sign(expression: &str) -> String {
    if expression == "0" || expression.is_empty() {
        return "−0".to_string();
    }
    if let Some(inner) = expression
        .strip_prefix("−(")
        .or_else(|| expression.strip_prefix("-("))
        .and_then(|wrapped| wrapped.strip_suffix(')'))
    {
        return inner.to_string();
    }
    let unsigned = expression
        .strip_prefix('−')
        .or_else(|| expression.strip_prefix('-'));
    if let Some(unsigned) = unsigned.filter(|unsigned| {
        unsigned
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
    }) {
        return unsigned.to_string();
    }
    if expression
        .chars()
        .all(|character| character.is_ascii_digit() || character == '.')
    {
        return format!("−{expression}");
    }
    format!("−({expression})")
}

#[cfg(test)]
mod key_and_sign_tests {
    use super::{append_calculator_key, toggle_calculator_sign};

    #[test]
    fn appends_digits_and_decimals() {
        for (expression, key, expected) in [
            ("0", "5", Some("5")), ("−0", "5", Some("−5")),
            ("-0", "5", Some("-5")), ("", ".", Some("0.")),
            ("2×", ".", Some("2×0.")), ("1.2", ".", None),
            ("1.2+3", ".", Some("1.2+3.")),
        ] {
            assert_eq!(append_calculator_key(expression, key).as_deref(), expected);
        }
    }

    #[test]
    fn appends_operators_and_percent() {
        for (expression, key, expected) in [
            ("", "+", None), ("", "-", Some("−")),
            ("−", "−", Some("−−")), ("−", "+", None),
            ("2+", "×", Some("2×")), ("2", "÷", Some("2÷")),
            ("2", "percent", Some("2%")), ("(2)", "percent", Some("(2)%")),
            ("2+", "percent", None), ("2", "unknown", None),
        ] {
            assert_eq!(append_calculator_key(expression, key).as_deref(), expected);
        }
    }

    #[test]
    fn toggles_sign_for_numbers_and_expressions() {
        for (expression, expected) in [
            ("", "−0"), ("0", "−0"), ("−0", "0"), ("-12.5", "12.5"),
            ("12.5", "−12.5"), ("1+2", "−(1+2)"),
            ("−(1+2)", "1+2"), ("-(1+2)", "1+2"),
        ] {
            assert_eq!(toggle_calculator_sign(expression), expected);
        }
    }
}
