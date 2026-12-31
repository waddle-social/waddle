/// Validates that a URL is an HTTPS endpoint without embedded userinfo credentials.
bool isSafeHttpsUrl(String value) {
  final uri = Uri.tryParse(value.trim());
  return uri != null &&
      uri.scheme == 'https' &&
      uri.host.isNotEmpty &&
      uri.userInfo.isEmpty;
}

/// Identifies a message consisting of a single HTTPS image or GIPHY media URL.
bool isInlineImageUrl(String body) {
  final value = body.trim();
  if (value.contains(RegExp(r'\s')) || !isSafeHttpsUrl(value)) return false;
  final uri = Uri.parse(value);
  final giphy =
      uri.host == 'i.giphy.com' ||
      RegExp(r'^media\d*\.giphy\.com$').hasMatch(uri.host);
  return giphy ||
      RegExp(
        r'\.(gif|png|jpe?g|webp|avif|bmp)$',
        caseSensitive: false,
      ).hasMatch(uri.path);
}
