// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A `#[test]` that asks its crate whether it is expected to fail.
//!
//! A test crate that starts with `#[macro_use] extern crate expected_failures;`
//! gets this attribute wherever its files say `#[test]`, macros included. So a
//! file of tests can run a second time against another implementation, without
//! a change, and what fails there is listed in one place.
//!
//! The crate has a function `expected::run(test: &str, body: impl FnOnce())`,
//! which gets the path of the test with its modules and decides.

use proc_macro::Delimiter;
use proc_macro::Group;
use proc_macro::TokenStream;
use proc_macro::TokenTree;

/// The standard `#[test]`, with its body handed to `crate::expected::run`.
#[proc_macro_attribute]
pub fn test(_: TokenStream, item: TokenStream) -> TokenStream {
    let mut item: Vec<TokenTree> = item.into_iter().collect();
    let body = item.pop().expect("a function ends with its body");
    let name = item
        .windows(2)
        .find(|pair| pair[0].to_string() == "fn")
        .map(|pair| pair[1].to_string())
        .expect("`#[test]` is on a function");
    let path = format!(r#"concat!(module_path!(), "::{name}"), move ||"#);
    let mut arguments: TokenStream = parse(&path);
    arguments.extend([body]);
    let mut call = parse("crate::expected::run");
    call.extend([group(Delimiter::Parenthesis, arguments)]);
    let mut test = parse("#[::core::prelude::v1::test]");
    test.extend(item);
    test.extend([group(Delimiter::Brace, call)]);
    test
}

fn parse(source: &str) -> TokenStream {
    source.parse().expect("valid tokens")
}

fn group(delimiter: Delimiter, content: TokenStream) -> TokenTree {
    Group::new(delimiter, content).into()
}
