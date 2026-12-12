import 'dart:async';
import 'dart:convert';

import 'package:desktop_drop/desktop_drop.dart';
import 'package:flutter/foundation.dart' show defaultTargetPlatform, kIsWeb;
import 'package:flutter/gestures.dart' show TapGestureRecognizer;
// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../bridge.dart';
import '../design.dart';
import '../page_coverage_observer.dart';
import '../runtime/name_cache.dart';
import 'composer_emoji_picker.dart';
import '../runtime/remote_media_policy.dart';
import 'conversation_media_widgets.dart';
import 'gif_picker.dart';
import 'media_gallery.dart';
import 'message_media.dart';
import 'remote_host_badge.dart';
import 'trip_plan.dart';
import 'room_extensions.dart';
import 'verified_image.dart';

part 'conversation_chrome.dart';
part 'conversation_options.dart';

/// Presentation only. Native conversation view models retain ownership of
/// delivery, encryption, history cursors, read markers and XMPP action IDs.
class ConversationScreen extends StatefulWidget {
  const ConversationScreen({
    super.key,
    required this.bridge,
    required this.jid,
    required this.title,
    required this.group,
    this.threadId,
    this.focusComposer = false,
  });

  final WaddleBridge bridge;
  final String jid;
  final String title;
  final bool group;
  final String? threadId;
  final bool focusComposer;

  @override
  State<ConversationScreen> createState() => _ConversationScreenState();
}

class _ConversationScreenState extends State<ConversationScreen>
    with WidgetsBindingObserver, RouteAware, RestorationMixin
    implements PopupCoverageAware {
  static int _nextViewId = 0;
  final _restorableDraft = RestorableTextEditingController();
  final _restorableMentions = RestorableString('[]');
  final _savedScrollOffset = RestorableDouble(0);
  TextEditingController? _observedDraft;
  TextEditingController get _draft => _restorableDraft.value;
  final _scroll = ScrollController();
  final _focus = FocusNode();
  late final StreamSubscription<Map<String, dynamic>> _replyNavigation;
  final _images = VerifiedImageCache();
  final _avatarBytes = <String, Uint8List>{};
  final _avatarPending = <String, Future<Uint8List?>>{};
  final _avatarFailed = <String>{};
  late int _accountGeneration;
  late bool _connected;
  int _avatarEpoch = 0;
  Map<String, dynamic>? _reply;
  Map<String, dynamic>? _edit;
  String? _error;
  bool _sending = false;
  bool _startingCall = false;
  final _droppedFiles = <String>[];
  bool _dragOverComposer = false;
  bool _opening = true;
  bool _openedOnce = false;
  bool _openStarted = false;
  bool _active = true;
  bool _searchOpen = false;
  bool _popupCovered = false;
  bool _foreground = true;
  bool? _reportedVisible;
  int _visibilityRevision = 0;
  bool _atNewest = true;
  String? _mentionQuery;
  String? _autocompleteKind;
  List<Map<String, dynamic>> _mentions = [];
  List<Map<String, dynamic>> _autocompleteItems = [];
  Map<String, List<String>>? _emojiCatalog;
  Timer? _mentionTimer;
  int _mentionGeneration = 0;
  String _previousDraft = '';
  final RemoteMediaConsent _mediaConsent = RemoteMediaConsent();
  String? _mediaAccountKey;
  final TextEditingController _passwordController = TextEditingController();
  bool _joiningPassword = false;
  Timer? _previewTimer;
  int _previewGeneration = 0;
  String? _previewUrl;
  Map<String, dynamic>? _composerPreview;
  String? _dismissedPreviewUrl;
  final _mentionRefs = <Map<String, dynamic>>[];
  Map<String, dynamic>? _lastEdit;
  int _restoredEditAttempt = 0;
  Map<String, dynamic> _roomCallState = {};
  String _roomCallVersion = '';
  final _viewId = 'conversation-${++_nextViewId}';
  ModalRoute<void>? _route;

  Map<String, dynamic> get _args => {
    'jid': widget.jid,
    'group': widget.group,
    'viewId': _viewId,
    'atNewestEdge': _atNewest,
    if (widget.threadId != null) 'threadId': widget.threadId,
  };

  bool get _canRead => _active && !_popupCovered && _foreground;

  Map<String, dynamic> get _data {
    final value = widget.bridge.conversation(widget.jid);
    return value['viewId'] != null && value['viewId'] != _viewId
        ? const {}
        : value;
  }

  bool get _isGroupDm => _maps(
    widget.bridge.home['rooms'],
  ).any((room) => room['jid'] == widget.jid && room['groupDm'] == true);

  @override
  String get restorationId =>
      'conversation:${widget.jid}:${widget.threadId ?? 'main'}';

  @override
  void restoreState(RestorationBucket? oldBucket, bool initialRestore) {
    _observedDraft?.removeListener(_onDraft);
    registerForRestoration(_restorableDraft, 'draft');
    registerForRestoration(_restorableMentions, 'mentions');
    registerForRestoration(_savedScrollOffset, 'scroll-edge');
    _observedDraft = _draft;
    _draft.addListener(_onDraft);
    _previousDraft = _draft.text;
    _atNewest = _savedScrollOffset.value <= 72;
    _mentionRefs.clear();
    try {
      for (final ref in _maps(jsonDecode(_restorableMentions.value))) {
        final start = ref['start'];
        final end = ref['end'];
        if (start is int &&
            end is int &&
            start >= 0 &&
            end >= start &&
            end <= _draft.text.length &&
            _draft.text.substring(start, end) == ref['text'] &&
            ref['uri'] is String) {
          _mentionRefs.add(ref);
        }
      }
    } on FormatException {
      _restorableMentions.value = '[]';
    }
  }

  void _saveMentions() {
    _restorableMentions.value = jsonEncode(_mentionRefs);
  }

  @override
  void initState() {
    super.initState();
    _accountGeneration = widget.bridge.generation;
    _connected = widget.bridge.topic('connection')['state'] == 'ready';
    final lifecycle = WidgetsBinding.instance.lifecycleState;
    _foreground = lifecycle == null || lifecycle == AppLifecycleState.resumed;
    WidgetsBinding.instance.addObserver(this);
    widget.bridge.addListener(_bridgeChanged);
    _scroll.addListener(_onScroll);
    _replyNavigation = widget.bridge.navigation.listen((event) {
      if (event['compose'] == true &&
          event['jid'] == widget.jid &&
          event['threadId'] == widget.threadId &&
          _route?.isCurrent == true) {
        _focus.requestFocus();
      }
    });
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted && _active) {
        unawaited(_open());
      }
    });
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _foreground = state == AppLifecycleState.resumed;
    _syncVisibility();
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    final route = ModalRoute.of<void>(context);
    if (route != _route) {
      waddleRoutes.unsubscribe(this);
      _route = route;
      if (route != null) {
        waddleRoutes.subscribe(this, route);
      }
    }
  }

  @override
  void didPushNext() {
    _active = false;
    _syncVisibility();
  }

  @override
  void didPopNext() {
    _active = true;
    unawaited(_open());
  }

  @override
  void didChangePopupCoverage(bool covered) {
    _popupCovered = covered;
    _syncVisibility();
  }

  void _syncVisibility() {
    final revision = ++_visibilityRevision;
    if (!mounted || !_openStarted) return;
    if (!_canRead) {
      if (_reportedVisible != false) {
        _reportedVisible = false;
        unawaited(_command('conversation.visibility', {'visible': false}));
      }
      return;
    }
    if (_reportedVisible == true) return;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || revision != _visibilityRevision || !_canRead) return;
      _reportedVisible = true;
      unawaited(_command('conversation.visibility', {'visible': true}));
      _readNewest();
    });
    WidgetsBinding.instance.ensureVisualUpdate();
  }

  Future<void> _open() async {
    if (!mounted || !_active) {
      return;
    }
    setState(() => _opening = true);
    _openStarted = true;
    final opening = _command('conversation.open', {
      'atNewestEdge': _canRead && _atNewest,
    });
    _reportedVisible = true;
    _syncVisibility();
    await opening;
    _openedOnce = _openedOnce || _error == null;
    if (!mounted || !_active) {
      return;
    }
    setState(() => _opening = false);
    _syncVisibility();
    _readNewest();
    if (widget.group) {
      unawaited(_refreshRoomCallState());
    }
  }

  Future<void> _refreshRoomCallState() async {
    if (!widget.group || !mounted) {
      return;
    }
    final value = await _command('call.roomState');
    if (mounted && value is Map) {
      setState(() => _roomCallState = Map<String, dynamic>.from(value));
    }
  }

  Future<dynamic> _command(
    String method, [
    Map<String, dynamic> values = const {},
  ]) async {
    final previousError = _error;
    const quiet = {
      'conversation.open',
      'conversation.visibility',
      'conversation.read',
      'conversation.typing',
      'call.roomState',
    };
    try {
      final arguments = {..._args, ...values};
      final result = quiet.contains(method)
          ? await widget.bridge.invokeQuiet(method, arguments)
          : await widget.bridge.invoke(method, arguments);
      if (mounted &&
          _error != null &&
          _error == previousError &&
          !quiet.contains(method)) {
        setState(() => _error = null);
      }
      return result;
    } on PlatformException catch (error) {
      if (mounted && !quiet.contains(method)) {
        setState(() => _error = error.message ?? error.code);
      }
    } catch (error) {
      if (mounted && !quiet.contains(method)) {
        setState(() => _error = error.toString());
      }
    }
    return null;
  }

  void _readNewest() {
    if (_canRead && _openedOnce) {
      unawaited(_command('conversation.read', {'atNewestEdge': _atNewest}));
    }
  }

  Future<bool?> _sendImmediate(
    String method, [
    Map<String, dynamic> values = const {},
  ]) async {
    if (_sending) {
      return null;
    }
    if (_edit != null) {
      setState(
        () => _error =
            'Finish or cancel your edit before sending a file, GIF, or sticker.',
      );
      return null;
    }
    final reply = _reply;
    final arguments = {..._args, ...values, 'replyTo': reply?['id']};
    setState(() {
      _sending = true;
      _error = null;
    });
    try {
      final result = await widget.bridge.invoke(method, arguments);
      final accepted = result == true || result is String && result.isNotEmpty;
      if (mounted && accepted) {
        setState(() {
          if (identical(_reply, reply)) {
            _reply = null;
          }
        });
        _jumpToNewest();
      }
      return accepted
          ? true
          : result == false
          ? false
          : null;
    } on PlatformException catch (error) {
      if (mounted) {
        setState(() => _error = error.message ?? error.code);
      }
    } catch (error) {
      if (mounted) {
        setState(() => _error = error.toString());
      }
    } finally {
      if (mounted) {
        setState(() => _sending = false);
      }
    }
    return null;
  }

  void _onScroll() {
    if (!_scroll.hasClients || !_active) {
      return;
    }
    final position = _scroll.position;
    _savedScrollOffset.value = position.pixels;
    // Both layouts put their live edge at scroll offset zero.
    final atEdge = position.pixels <= 72;
    if (atEdge != _atNewest) {
      setState(() => _atNewest = atEdge);
      _readNewest();
    }
    if (position.extentAfter < 180 &&
        _data['loadingOlder'] != true &&
        _data['reachedStart'] != true) {
      // Automatic paging must not raise an error banner; the explicit
      // "load older" control still reports failures.
      unawaited(
        widget.bridge
            .invokeQuiet('conversation.history', _args)
            .then<void>((_) {}, onError: (Object _) {}),
      );
    }
  }

  void _onDraft() {
    if (!_active) {
      return;
    }
    if (_continueListOnNewline()) {
      return;
    }
    final textChanged = _draft.text != _previousDraft;
    _reconcileMentions();
    _saveMentions();
    if (textChanged && _draft.text.isNotEmpty) {
      unawaited(_command('conversation.typing'));
    }
    final text = _draft.text;
    _scheduleComposerLinkPreview(text);
    final caret = _draft.selection.baseOffset.clamp(0, text.length).toInt();
    _updateAutocomplete(text, caret);
  }

  bool _continueListOnNewline() {
    final text = _draft.text;
    final selection = _draft.selection;
    if (!selection.isCollapsed || text.length != _previousDraft.length + 1) {
      return false;
    }
    final caret = selection.baseOffset;
    if (caret <= 0 ||
        caret > text.length ||
        text.codeUnitAt(caret - 1) != 0x0A) {
      return false;
    }
    if (text.substring(0, caret - 1) + text.substring(caret) !=
        _previousDraft) {
      return false;
    }
    final beforeNewline = text.substring(0, caret - 1);
    final lineStart = beforeNewline.lastIndexOf('\n') + 1;
    final prevLine = beforeNewline.substring(lineStart);
    final match = RegExp(r'^(\s*)([*+-]|(\d+)\.)\s+(.*)$').firstMatch(prevLine);
    if (match == null) {
      return false;
    }
    if (match.group(4)!.trim().isEmpty) {
      _draft.value = TextEditingValue(
        text: text.replaceRange(lineStart, caret, ''),
        selection: TextSelection.collapsed(offset: lineStart),
      );
      return true;
    }
    final indent = match.group(1)!;
    final numberText = match.group(3);
    final nextMarker = numberText != null
        ? '${int.parse(numberText) + 1}.'
        : match.group(2)!;
    final insertion = '$indent$nextMarker ';
    _draft.value = TextEditingValue(
      text: text.replaceRange(caret, caret, insertion),
      selection: TextSelection.collapsed(offset: caret + insertion.length),
    );
    return true;
  }

  void _scheduleComposerLinkPreview(String text) {
    final match = RegExp(r'https?://[^\s<>]+').firstMatch(text);
    final candidate = match?.group(0)?.replaceFirst(RegExp(r'[.,;!?)]+$'), '');
    final uri = candidate == null ? null : Uri.tryParse(candidate);
    final url =
        uri != null &&
            uri.hasAuthority &&
            (uri.scheme == 'https' || uri.scheme == 'http')
        ? candidate
        : null;
    if (url == null) {
      _previewTimer?.cancel();
      _previewGeneration++;
      if (_previewUrl != null || _composerPreview != null) {
        setState(() {
          _previewUrl = null;
          _composerPreview = null;
        });
      }
      return;
    }
    if (url == _dismissedPreviewUrl) {
      _previewTimer?.cancel();
      _previewGeneration++;
      if (_previewUrl != url || _composerPreview != null) {
        setState(() {
          _previewUrl = url;
          _composerPreview = null;
        });
      }
      return;
    }
    if (url == _previewUrl) {
      return;
    }
    _previewUrl = url;
    _previewTimer?.cancel();
    if (_composerPreview != null) {
      setState(() => _composerPreview = null);
    }
    final generation = ++_previewGeneration;
    _previewTimer = Timer(const Duration(milliseconds: 400), () async {
      final result = await widget.bridge.invokeQuiet('link.preview', {
        'scopeJid': widget.jid,
        'url': url,
      });
      if (!mounted || generation != _previewGeneration || _previewUrl != url) {
        return;
      }
      if (result is! Map) {
        return;
      }
      final raw = Map<String, dynamic>.from(result);
      final map = raw['preview'] is Map
          ? Map<String, dynamic>.from(raw['preview'] as Map)
          : raw;
      final imageMap = map['image'] is Map
          ? Map<String, dynamic>.from(map['image'] as Map)
          : const <String, dynamic>{};
      final imageUrl = _str(
        map['imageUrl'],
        _str(map['image_url'], _str(imageMap['url'])),
      );
      final title = _str(map['title']);
      final description = _str(map['description']);
      final siteName = _str(map['siteName'], _str(map['site_name']));
      final hasMeta =
          title.isNotEmpty ||
          description.isNotEmpty ||
          imageUrl.isNotEmpty ||
          siteName.isNotEmpty;
      if (hasMeta) {
        setState(
          () => _composerPreview = {
            ...map,
            if (imageUrl.isNotEmpty) 'imageUrl': imageUrl,
            if (siteName.isNotEmpty) 'siteName': siteName,
            'url': _str(
              map['normalized_url'],
              _str(map['original_url'], _str(map['url'], url)),
            ),
          },
        );
      }
    });
  }

  void _updateAutocomplete(String text, int caret) {
    final before = text.substring(0, caret);
    final atMatch = RegExp(r'(?:^|\s)@([^\s@]*)$').firstMatch(before);
    if (atMatch != null) {
      final query = atMatch.group(1)!;
      if (_autocompleteKind != '@' || _autocompleteItems.isNotEmpty) {
        setState(() {
          _autocompleteKind = '@';
          _autocompleteItems = [];
        });
      }
      if (query == _mentionQuery) {
        return;
      }
      _mentionQuery = query;
      _mentionTimer?.cancel();
      final generation = ++_mentionGeneration;
      _mentionTimer = Timer(const Duration(milliseconds: 250), () async {
        final result = await _command('conversation.mentionSearch', {
          'query': query,
        });
        if (mounted &&
            generation == _mentionGeneration &&
            _autocompleteKind == '@') {
          final rows = _maps(result);
          setState(
            () => _mentions = rows.isNotEmpty || !widget.group
                ? rows
                : [
                    for (final name in ['everyone', 'here'])
                      if (name.startsWith(query.toLowerCase()))
                        {'name': name, 'username': name, 'special': true},
                  ],
          );
        }
      });
      return;
    }

    _mentionQuery = null;
    _mentionTimer?.cancel();
    _mentionGeneration++;

    final hashMatch = RegExp(r'(?:^|\s)#([^\s#]*)$').firstMatch(before);
    if (hashMatch != null) {
      final query = hashMatch.group(1)!.toLowerCase();
      final seenJids = <String>{};
      final matches = <Map<String, dynamic>>[];
      for (final room in _maps(widget.bridge.home['rooms'])) {
        final jid = _str(room['jid']);
        final name = _str(room['name'], jid.split('@').first);
        if (jid.isEmpty || !seenJids.add(jid)) continue;
        if (query.isEmpty ||
            name.toLowerCase().contains(query) ||
            jid.toLowerCase().contains(query)) {
          matches.add({'name': name, 'jid': jid});
          if (matches.length >= 8) break;
        }
      }
      setState(() {
        _mentions = [];
        _autocompleteKind = '#';
        _autocompleteItems = matches;
      });
      return;
    }

    final slashMatch = RegExp(r'^/([^\s/]*)$').firstMatch(before);
    if (slashMatch != null) {
      final query = slashMatch.group(1)!.toLowerCase();
      final commands = <Map<String, dynamic>>[
        {'name': 'shrug', 'description': r'Append ¯\_(ツ)_/¯ to your message'},
        {
          'name': 'tableflip',
          'description': 'Append (╯°□°)╯︵ ┻━┻ to your message',
        },
        if (widget.group && !_isGroupDm) ...[
          {'name': 'topic', 'description': 'Set the room topic'},
          {'name': 'invite', 'description': 'Invite someone to this room'},
        ],
        if (widget.group)
          {
            'name': 'leave',
            'description': _isGroupDm ? 'Leave this group' : 'Leave this room',
          },
      ];
      final matches = commands
          .where((c) => _str(c['name']).startsWith(query))
          .toList();
      setState(() {
        _mentions = [];
        _autocompleteKind = '/';
        _autocompleteItems = matches;
      });
      return;
    }

    final emojiMatch = RegExp(
      r'(?:^|\s):([a-zA-Z0-9_+-]{2,})$',
    ).firstMatch(before);
    if (emojiMatch != null) {
      final query = emojiMatch.group(1)!.toLowerCase();
      final catalog = _emojiCatalog;
      if (catalog == null) {
        final bundle = DefaultAssetBundle.of(context);
        _emojiCatalog = const {};
        unawaited(() async {
          try {
            final loaded = await ComposerEmojiPicker.loadCatalog(bundle);
            if (!mounted) return;
            _emojiCatalog = loaded;
            final currentText = _draft.text;
            final currentCaret = _draft.selection.baseOffset
                .clamp(0, currentText.length)
                .toInt();
            _updateAutocomplete(currentText, currentCaret);
          } catch (_) {
            // Keep empty catalog when running without bundled assets.
          }
        }());
        return;
      }
      final exact = <Map<String, dynamic>>[];
      final partial = <Map<String, dynamic>>[];
      for (final entry in catalog.entries) {
        final words = entry.value;
        if (words.isEmpty) continue;
        final primary = words.first.toLowerCase();
        if (primary.startsWith(query)) {
          exact.add({
            'emoji': entry.key,
            'shortcode': words.first,
            'name': words.skip(1).take(2).join(', ').replaceAll('_', ' '),
          });
        } else if (words.any((w) => w.toLowerCase().contains(query))) {
          partial.add({
            'emoji': entry.key,
            'shortcode': words.first,
            'name': words.skip(1).take(2).join(', ').replaceAll('_', ' '),
          });
        }
        if (exact.length >= 8) break;
      }
      final matches = [...exact, ...partial].take(8).toList();
      setState(() {
        _mentions = [];
        _autocompleteKind = ':';
        _autocompleteItems = matches;
      });
      return;
    }

    if (_autocompleteKind != null ||
        _mentions.isNotEmpty ||
        _autocompleteItems.isNotEmpty) {
      setState(() {
        _autocompleteKind = null;
        _mentions = [];
        _autocompleteItems = [];
      });
    }
  }

  void _insertAutocompleteItem(String trigger, String replacement) {
    final text = _draft.text;
    final caret = _draft.selection.baseOffset.clamp(0, text.length).toInt();
    final before = text.substring(0, caret);
    final pattern = switch (trigger) {
      '#' => RegExp(r'#[^\s#]*$'),
      '/' => RegExp(r'^/[^\s/]*$'),
      ':' => RegExp(r':[a-zA-Z0-9_+-]*$'),
      _ => RegExp(r'@[^\s@]*$'),
    };
    final match = pattern.firstMatch(before);
    if (match == null) {
      return;
    }
    _draft.value = TextEditingValue(
      text: text.replaceRange(match.start, caret, replacement),
      selection: TextSelection.collapsed(
        offset: match.start + replacement.length,
      ),
    );
    setState(() {
      _autocompleteKind = null;
      _autocompleteItems = [];
      _mentions = [];
      _mentionQuery = null;
    });
    _focus.requestFocus();
  }

  void _insertMention(Map<String, dynamic> person) {
    final text = _draft.text;
    final caret = _draft.selection.baseOffset.clamp(0, text.length).toInt();
    final before = text.substring(0, caret);
    final match = RegExp(r'@[^\s@]*$').firstMatch(before);
    if (match == null) {
      return;
    }
    final name = _str(
      person['name'],
      _str(person['username'], _str(person['jid']).split('@').first),
    );
    final replacement = '@$name ';
    _draft.value = TextEditingValue(
      text: text.replaceRange(match.start, caret, replacement),
      selection: TextSelection.collapsed(
        offset: match.start + replacement.length,
      ),
    );
    final jid = _str(person['jid']);
    final uri = person['special'] == true
        ? null
        : person['uri'] ?? (jid.isEmpty ? null : 'xmpp:$jid');
    if (uri != null) {
      _mentionRefs.add({
        'start': match.start,
        'end': match.start + replacement.length - 1,
        'text': replacement.trimRight(),
        'uri': uri,
      });
      _saveMentions();
    }
    _focus.requestFocus();
  }

  void _reconcileMentions() {
    final next = _draft.text;
    if (next == _previousDraft) {
      return;
    }
    var prefix = 0;
    while (prefix < next.length &&
        prefix < _previousDraft.length &&
        next.codeUnitAt(prefix) == _previousDraft.codeUnitAt(prefix)) {
      prefix++;
    }
    var suffix = 0;
    while (suffix < next.length - prefix &&
        suffix < _previousDraft.length - prefix &&
        next.codeUnitAt(next.length - 1 - suffix) ==
            _previousDraft.codeUnitAt(_previousDraft.length - 1 - suffix)) {
      suffix++;
    }
    final oldEnd = _previousDraft.length - suffix;
    final delta = next.length - _previousDraft.length;
    _mentionRefs.removeWhere((ref) {
      var start = ref['start'] as int;
      var end = ref['end'] as int;
      if (oldEnd <= start) {
        start += delta;
        end += delta;
      } else if (prefix < end) {
        return true;
      }
      if (start < 0 ||
          end > next.length ||
          next.substring(start, end) != ref['text']) {
        return true;
      }
      ref['start'] = start;
      ref['end'] = end;
      return false;
    });
    _previousDraft = next;
  }

  void _bridgeChanged() {
    final generation = widget.bridge.generation;
    final connected = widget.bridge.topic('connection')['state'] == 'ready';
    if (generation != _accountGeneration) {
      _accountGeneration = generation;
      _droppedFiles.clear();
      _dragOverComposer = false;
      _images.clear();
      _avatarBytes.clear();
      _avatarFailed.clear();
      _avatarPending.clear();
      _avatarEpoch++;
      _mediaConsent.clear();
      _mediaAccountKey = null;
      _passwordController.clear();
      _joiningPassword = false;
      _previewTimer?.cancel();
      _previewGeneration++;
      _previewUrl = null;
      _composerPreview = null;
      _dismissedPreviewUrl = null;
      _mentionTimer?.cancel();
      _mentionGeneration++;
      _mentionQuery = null;
      _autocompleteKind = null;
      _mentions = [];
      _autocompleteItems = [];
    }
    _syncMediaAccount();
    if (connected != _connected) {
      _connected = connected;
      _avatarEpoch++;
      _avatarPending.clear();
      if (connected) _avatarFailed.clear();
    }
    if (mounted && _active && widget.group) {
      final rooms = _maps(widget.bridge.home['rooms']);
      final room = rooms.firstWhere(
        (value) => value['jid'] == widget.jid,
        orElse: () => <String, dynamic>{},
      );
      final version =
          '${widget.bridge.call['state']}:${widget.bridge.call['peerJid']}:${room['live']}:${room['video']}:${(room['huddle'] as List?)?.length}';
      if (version != _roomCallVersion) {
        _roomCallVersion = version;
        unawaited(_refreshRoomCallState());
      }
    }
    final composer = widget.bridge.topic('composer');
    final attempt = (composer['attempt'] as num? ?? 0).toInt();
    if (!mounted ||
        composer['jid'] != widget.jid ||
        (composer['viewId'] != null && composer['viewId'] != _viewId) ||
        composer['mode'] != 'editing' ||
        attempt <= _restoredEditAttempt ||
        _lastEdit == null) {
      return;
    }
    _restoredEditAttempt = attempt;
    setState(() {
      _edit = _lastEdit;
      _draft.text = _str(composer['body']);
    });
  }

  Future<void> _send() async {
    if (_data['canSpeak'] == false) {
      return;
    }
    final rawText = _draft.text;
    var body = rawText.trim();
    if (body.isEmpty || _sending) {
      return;
    }
    final editing = _edit;
    var transformed = false;
    if (editing == null && body.startsWith('/')) {
      final space = body.indexOf(RegExp(r'\s'));
      final command = (space < 0 ? body : body.substring(0, space))
          .toLowerCase();
      final arg = space < 0 ? '' : body.substring(space + 1).trim();
      switch (command) {
        case '/shrug':
          body = arg.isEmpty ? r'¯\_(ツ)_/¯' : '$arg ¯\\_(ツ)_/¯';
          transformed = true;
        case '/tableflip':
          body = arg.isEmpty ? '(╯°□°)╯︵ ┻━┻' : '$arg (╯°□°)╯︵ ┻━┻';
          transformed = true;
        case '/topic':
          if (widget.group) {
            _draft.clear();
            if (arg.isNotEmpty) {
              await _setRoomTopic(arg);
            } else {
              await _promptRoomTopic();
            }
            return;
          }
        case '/invite':
          if (widget.group && !_isGroupDm) {
            _draft.clear();
            final parts = arg.isEmpty
                ? const <String>[]
                : arg.split(RegExp(r'\s+'));
            final jid = parts.isNotEmpty ? parts.first : null;
            final reason = parts.length > 1
                ? arg.substring(parts.first.length).trim()
                : null;
            await _inviteToRoom(initialJid: jid, initialReason: reason);
            return;
          }
        case '/leave':
          if (widget.group && arg.isEmpty) {
            _draft.clear();
            await _menu(_isGroupDm ? 'leave' : 'leaveHome');
            return;
          }
      }
    }
    setState(() => _sending = true);
    if (editing != null) {
      _lastEdit = editing;
    }
    final trimStart = transformed ? 0 : rawText.indexOf(body);
    await _command(
      editing == null ? 'conversation.send' : 'conversation.edit',
      {
        'body': body,
        if (editing != null) 'targetId': editing['id'],
        'replyTo': _reply?['id'],
        'mentions': transformed
            ? const []
            : [
                for (final ref in _mentionRefs)
                  if ((ref['start'] as int) >= trimStart &&
                      (ref['end'] as int) <= trimStart + body.length)
                    {
                      'uri': ref['uri'],
                      'begin': body
                          .substring(0, (ref['start'] as int) - trimStart)
                          .runes
                          .length,
                      'end': body
                          .substring(0, (ref['end'] as int) - trimStart)
                          .runes
                          .length,
                    },
              ],
      },
    );
    if (!mounted) {
      return;
    }
    setState(() {
      _sending = false;
      if (_error == null) {
        _draft.clear();
        _reply = null;
        _edit = null;
        _previewTimer?.cancel();
        _previewUrl = null;
        _composerPreview = null;
        _dismissedPreviewUrl = null;
        _mentionQuery = null;
        _autocompleteKind = null;
        _mentions = [];
        _autocompleteItems = [];
      }
    });
    if (_error == null) {
      _jumpToNewest();
    }
  }

  void _jumpToNewest() {
    if (_scroll.hasClients) {
      final disableMotion = MediaQuery.disableAnimationsOf(context);
      if (disableMotion) {
        _scroll.jumpTo(0);
      } else {
        unawaited(
          _scroll.animateTo(
            0,
            duration: const Duration(milliseconds: 240),
            curve: Curves.easeOutCubic,
          ),
        );
      }
    }
  }

  @override
  void dispose() {
    unawaited(_replyNavigation.cancel());
    _active = false;
    WidgetsBinding.instance.removeObserver(this);
    widget.bridge.removeListener(_bridgeChanged);
    waddleRoutes.unsubscribe(this);
    _mentionTimer?.cancel();
    for (final recognizer in _mentionRecognizers.values) {
      recognizer.dispose();
    }
    _previewTimer?.cancel();
    _passwordController.dispose();
    unawaited(
      widget.bridge
          .invoke('conversation.close', _args)
          .catchError((Object _) => null),
    );
    _observedDraft?.removeListener(_onDraft);
    _restorableDraft.dispose();
    _restorableMentions.dispose();
    _savedScrollOffset.dispose();
    _scroll.dispose();
    _focus.dispose();
    super.dispose();
  }

  List<List<_ChatOption>> _optionGroups(bool canConfigure) {
    final groupDm = _isGroupDm;
    final room = widget.group && !groupDm;
    final blocked = (widget.bridge.home['blockedJids'] as List? ?? const [])
        .contains(widget.jid);
    return [
      [
        if (widget.group)
          const _ChatOption('members', 'Members', Icons.people_outline_rounded),
        if (room)
          const _ChatOption(
            'inviteRoom',
            'Invite someone',
            Icons.person_add_alt_1_outlined,
          ),
        if (groupDm)
          const _ChatOption(
            'invite',
            'Invite to group',
            Icons.person_add_alt_1_outlined,
          ),
        const _ChatOption('threads', 'Threads', Icons.forum_outlined),
        const _ChatOption('pins', 'Pinned messages', Icons.push_pin_outlined),
        if (room) ...[
          const _ChatOption('planning', 'Trip plan', Icons.map_outlined),
          const _ChatOption(
            'extensions',
            'Room extensions',
            Icons.extension_outlined,
          ),
        ],
      ],
      [
        const _ChatOption(
          'notifications',
          'Notifications',
          Icons.notifications_none_rounded,
        ),
        if (room && canConfigure)
          const _ChatOption('settings', 'Room settings', Icons.tune_rounded),
        if (groupDm)
          const _ChatOption('rename', 'Rename group', Icons.edit_outlined),
        _ChatOption(
          'channelMedia',
          'Media in this chat',
          Icons.perm_media_outlined,
          enabled: _channelMediaOn,
        ),
        if (widget.group)
          _ChatOption(
            'serverMedia',
            'Media from ${_mediaServer.canonical}',
            Icons.dns_outlined,
            enabled: _serverMediaOn,
          ),
      ],
      [
        if (_roomCallState['canLeaveRetained'] == true)
          const _ChatOption(
            'leaveRoomCall',
            'Leave room call',
            Icons.call_end_outlined,
            destructive: true,
          ),
        if (!widget.group && widget.threadId == null)
          _ChatOption(
            'blockPeer',
            blocked ? 'Unblock user' : 'Block user',
            blocked ? Icons.lock_open_outlined : Icons.block_outlined,
            destructive: !blocked,
          ),
        if (room)
          const _ChatOption(
            'leaveHome',
            'Leave room',
            Icons.logout_outlined,
            destructive: true,
          ),
        if (groupDm)
          const _ChatOption(
            'leave',
            'Leave group',
            Icons.logout_rounded,
            destructive: true,
          ),
      ],
    ];
  }

  Widget _conversationOptions(bool wide, bool canConfigure) {
    const calls = [
      _ChatOption('audio', 'Start audio call', Icons.call_outlined),
      _ChatOption('video', 'Start video call', Icons.videocam_outlined),
    ];
    void refresh() {
      if (widget.group) unawaited(_refreshRoomCallState());
    }

    if (wide) {
      return PopupMenuButton<String>(
        tooltip: 'Conversation options',
        icon: const Icon(Icons.more_horiz_rounded),
        onOpened: refresh,
        onSelected: _menu,
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(18)),
        itemBuilder: (context) => [
          for (final call in calls) _menuItem(call.id, call.label, call.icon),
          for (final group in _optionGroups(canConfigure))
            if (group.isNotEmpty) ...[
              const PopupMenuDivider(),
              for (final option in group)
                _menuItem(option.id, option.actionLabel, option.icon),
            ],
        ],
      );
    }
    return IconButton(
      tooltip: 'Conversation options',
      icon: const Icon(Icons.more_horiz_rounded),
      onPressed: () async {
        refresh();
        final title = widget.title;
        final groups = _optionGroups(canConfigure);
        final selected = await showModalBottomSheet<String>(
          context: context,
          useSafeArea: true,
          isScrollControlled: true,
          showDragHandle: true,
          constraints: BoxConstraints(
            maxHeight: MediaQuery.sizeOf(context).height * .9,
            maxWidth: 600,
          ),
          builder: (_) =>
              _ChatOptionsSheet(title: title, calls: calls, groups: groups),
        );
        if (mounted && selected != null) await _menu(selected);
      },
    );
  }

  @override
  Widget build(BuildContext context) =>
      LayoutBuilder(builder: _conversationPane);

  Widget _conversationPane(
    BuildContext context,
    BoxConstraints pane,
  ) => AnimatedBuilder(
    animation: widget.bridge,
    builder: (context, _) {
      final data = _data;
      final social =
          data['newestFirst'] == true ||
          widget.bridge.preferences['timeline'] == 'social';
      final messages = _maps(data['messages']);
      final rows = messages.reversed.toList();
      final callState = widget.bridge.call['state'];
      final callBusy =
          callState != null && callState != 'idle' && callState != 'ended';
      final callHere =
          callBusy &&
          (widget.bridge.call['peerJid'] ?? widget.bridge.call['peer']) ==
              widget.jid;
      final joinCall = _roomCallState['controls'] == 'join';
      final typing = (data['typing'] as List? ?? const [])
          .map((value) => value.toString())
          .toList();
      final wide = pane.maxWidth >= 650;
      final inset = wide ? 24.0 : 12.0;
      final showHistory =
          data['loadingOlder'] == true || data['reachedStart'] != true;
      return Scaffold(
        appBar: AppBar(
          toolbarHeight: MediaQuery.textScalerOf(context).scale(18) > 26
              ? 88
              : 56,
          titleSpacing: Navigator.canPop(context) ? 4 : inset,
          backgroundColor: Theme.of(context).colorScheme.surface,
          title: _header(wide),
          bottom: PreferredSize(
            preferredSize: const Size.fromHeight(1),
            child: Divider(
              height: 1,
              color: Theme.of(context).colorScheme.outlineVariant,
            ),
          ),
          actions: [
            IconButton(
              tooltip: 'Search messages',
              icon: const Icon(Icons.search_rounded),
              onPressed: _search,
            ),
            if (wide)
              IconButton(
                tooltip: 'Pinned messages',
                icon: const Icon(Icons.push_pin_outlined),
                onPressed: () => _menu('pins'),
              ),
            if (widget.threadId == null &&
                pane.maxWidth >= 390 &&
                MediaQuery.textScalerOf(context).scale(16) < 25)
              IconButton(
                tooltip: callHere
                    ? 'Return to call'
                    : joinCall
                    ? 'Join room call'
                    : 'Start audio call',
                icon: _startingCall
                    ? const SizedBox(
                        width: 20,
                        height: 20,
                        child: CircularProgressIndicator(
                          strokeWidth: 2,
                          semanticsLabel: 'Connecting call',
                        ),
                      )
                    : Icon(
                        joinCall && _roomCallState['video'] == true
                            ? Icons.videocam_outlined
                            : Icons.call_outlined,
                      ),
                onPressed: _startingCall || callBusy && !callHere
                    ? null
                    : callHere
                    ? () => Navigator.of(context).restorablePushNamed('call')
                    : () => _startCall(
                        joinCall && _roomCallState['video'] == true,
                      ),
              ),
            if (wide && widget.threadId == null)
              IconButton(
                tooltip: 'Start video call',
                icon: const Icon(Icons.videocam_outlined),
                onPressed: _startingCall || callBusy
                    ? null
                    : () => _startCall(true),
              ),
            if (wide && widget.group)
              IconButton(
                tooltip: 'Members',
                icon: const Icon(Icons.people_outline_rounded),
                onPressed: () => _menu('members'),
              ),
            _conversationOptions(wide, data['canConfigure'] == true),
            const SizedBox(width: 8),
          ],
        ),
        body: SafeArea(
          top: false,
          child: Column(
            children: [
              if (_error != null)
                MaterialBanner(
                  content: Text(_error!),
                  leading: const Icon(Icons.error_outline),
                  actions: [
                    TextButton(
                      onPressed: () => setState(() => _error = null),
                      child: const Text('Dismiss'),
                    ),
                  ],
                ),
              if (data['uploadState'] == 'uploading')
                const LinearProgressIndicator(
                  semanticsLabel: 'Encrypting and uploading attachment',
                ),
              if (data['uploadState'] == 'failed' ||
                  data['uploadState'] == 'toolarge')
                Padding(
                  padding: const EdgeInsets.all(8),
                  child: Text(
                    data['uploadState'] == 'toolarge'
                        ? 'This file exceeds the server upload limit.'
                        : 'The attachment could not be uploaded. Please try again.',
                  ),
                ),
              if (_roomCallState['controls'] == 'join' &&
                  widget.threadId == null)
                Material(
                  color: Theme.of(context).colorScheme.secondaryContainer,
                  child: ListTile(
                    iconColor: Theme.of(
                      context,
                    ).colorScheme.onSecondaryContainer,
                    textColor: Theme.of(
                      context,
                    ).colorScheme.onSecondaryContainer,
                    leading: Icon(
                      _roomCallState['video'] == true
                          ? Icons.videocam_outlined
                          : Icons.call_outlined,
                    ),
                    title: Text(
                      '${_roomCallState['participantCount'] ?? 0} in the room call',
                    ),
                    trailing: TextButton(
                      onPressed: _startingCall
                          ? null
                          : () => _startCall(_roomCallState['video'] == true),
                      child: const Text('Join'),
                    ),
                  ),
                ),
              if (data['passwordRequired'] == true)
                Padding(
                  padding: const EdgeInsets.fromLTRB(12, 8, 12, 4),
                  child: Card.outlined(
                    key: const ValueKey('room-password-banner'),
                    margin: EdgeInsets.zero,
                    child: Padding(
                      padding: const EdgeInsets.all(12),
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          const Row(
                            children: [
                              Icon(Icons.lock_outline, size: 18),
                              SizedBox(width: 8),
                              Expanded(
                                child: Text('This room requires a password'),
                              ),
                            ],
                          ),
                          const SizedBox(height: 8),
                          Row(
                            children: [
                              Expanded(
                                child: TextField(
                                  controller: _passwordController,
                                  obscureText: true,
                                  enabled: !_joiningPassword,
                                  decoration: const InputDecoration(
                                    labelText: 'Room password',
                                    isDense: true,
                                  ),
                                  onSubmitted: (_) =>
                                      unawaited(_joinWithPassword()),
                                ),
                              ),
                              const SizedBox(width: 8),
                              FilledButton(
                                onPressed: _joiningPassword
                                    ? null
                                    : () => unawaited(_joinWithPassword()),
                                child: const Text('Join room'),
                              ),
                            ],
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
              Expanded(
                child: Stack(
                  children: [
                    if ((_opening || data['loading'] == true) && rows.isEmpty)
                      const Center(
                        child: CircularProgressIndicator(
                          semanticsLabel: 'Loading messages',
                        ),
                      )
                    else if (rows.isEmpty)
                      _ConversationEmptyState(
                        title: widget.title,
                        room: widget.group,
                        thread: widget.threadId != null,
                      )
                    else
                      ListView.builder(
                        shrinkWrap: true,
                        restorationId: 'timeline:$social',
                        key: PageStorageKey(
                          '${widget.jid}/${widget.threadId ?? ''}/$social',
                        ),
                        controller: _scroll,
                        reverse: !social,
                        keyboardDismissBehavior:
                            ScrollViewKeyboardDismissBehavior.onDrag,
                        padding: EdgeInsets.symmetric(
                          horizontal: wide ? 8 : 0,
                          vertical: 12,
                        ),
                        itemCount: rows.length + (showHistory ? 1 : 0),
                        itemBuilder: (context, index) {
                          if (index == rows.length) {
                            return Center(
                              child: Padding(
                                padding: const EdgeInsets.all(12),
                                child: data['loadingOlder'] == true
                                    ? const SizedBox(
                                        width: 20,
                                        height: 20,
                                        child: CircularProgressIndicator(
                                          strokeWidth: 2,
                                        ),
                                      )
                                    : TextButton(
                                        onPressed: () =>
                                            _command('conversation.history'),
                                        child: const Text(
                                          'Load earlier messages',
                                        ),
                                      ),
                              ),
                            );
                          }
                          final message = rows[index];
                          final previous = social
                              ? (index > 0 ? rows[index - 1] : null)
                              : (index + 1 < rows.length
                                    ? rows[index + 1]
                                    : null);
                          final date = _date(message);
                          final previousDate = previous == null
                              ? null
                              : _date(previous);
                          final separator =
                              date != null && !_sameDay(date, previousDate)
                              ? date
                              : null;
                          final grouped = _continuesGroup(
                            message,
                            previous,
                            social: social,
                          );
                          return Column(
                            children: [
                              if (separator != null) _dayLabel(separator),
                              if (!social && message['unreadDivider'] == true)
                                _unreadDivider(message),
                              _message(message, grouped, wide),
                              if (social && message['unreadDivider'] == true)
                                _unreadDivider(message),
                            ],
                          );
                        },
                      ),
                    if (!_atNewest)
                      Positioned(
                        right: 12,
                        bottom: 12,
                        child: FloatingActionButton.small(
                          heroTag: 'latest-${widget.jid}-${widget.threadId}',
                          tooltip: 'Jump to latest message',
                          onPressed: _jumpToNewest,
                          child: Icon(
                            social ? Icons.arrow_upward : Icons.arrow_downward,
                          ),
                        ),
                      ),
                  ],
                ),
              ),
              if (typing.isNotEmpty)
                Semantics(
                  liveRegion: true,
                  child: Padding(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 20,
                      vertical: 4,
                    ),
                    child: Align(
                      alignment: Alignment.centerLeft,
                      child: Text(
                        '${typing.join(', ')} ${typing.length == 1 ? 'is' : 'are'} typing…',
                        style: Theme.of(context).textTheme.labelSmall,
                      ),
                    ),
                  ),
                ),
              _dropTarget(_composer(pane.maxWidth)),
            ],
          ),
        ),
      );
    },
  );

  PopupMenuItem<String> _menuItem(String value, String label, IconData icon) =>
      PopupMenuItem(
        value: value,
        child: Row(
          children: [
            Icon(icon, size: 20),
            const SizedBox(width: 14),
            Expanded(child: Text(label)),
          ],
        ),
      );

  Widget _header(bool wide) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final room = _maps(
      widget.bridge.home['rooms'],
    ).where((room) => room['jid'] == widget.jid).toList();
    final person = _maps(
      widget.bridge.home['people'],
    ).where((person) => person['jid'] == widget.jid).toList();
    final here = room.isEmpty ? null : room.first['here'];
    final online =
        person.isNotEmpty &&
        ['available', 'chat'].contains(person.first['show']);
    final rawActivity = person.isEmpty ? null : person.first['activity'];
    final activityLabel = switch (rawActivity) {
      Map() => _str(
        rawActivity['text'],
        _str(
          rawActivity['specific'],
          _str(rawActivity['general']),
        ).replaceAll('_', ' '),
      ).trim(),
      String() => rawActivity.trim(),
      _ => '',
    };
    final description = room.isEmpty
        ? ''
        : _str(room.first['description']).trim();
    final roomMeta = [
      if (here != null) '$here here',
      if (description.isNotEmpty) description,
    ];
    final dmSubline = activityLabel.isNotEmpty
        ? (online
              ? 'Online now · $activityLabel'
              : '$activityLabel · ${widget.jid}')
        : (online ? 'Online now' : widget.jid);
    final subline = widget.threadId != null
        ? widget.title
        : widget.group
        ? (roomMeta.isEmpty ? widget.jid : roomMeta.join(' · '))
        : dmSubline;
    final isRemotePeer =
        !widget.group &&
        widget.threadId == null &&
        DisplayNameResolver.isRemoteJid(
          widget.jid,
          widget.bridge.session['jid'] as String?,
        );
    final remotePeerHost = isRemotePeer
        ? DisplayNameResolver.hostOf(widget.jid)
        : null;
    final title = Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Flexible(
          child: Text(
            widget.threadId == null ? widget.title : 'Thread',
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: theme.textTheme.titleMedium?.copyWith(
              fontWeight: FontWeight.w700,
              fontSize: 18,
            ),
          ),
        ),
        if (remotePeerHost != null) ...[
          const SizedBox(width: 6),
          Flexible(child: RemoteHostBadge(host: remotePeerHost, compact: true)),
        ],
      ],
    );
    final caption = Text(
      subline,
      maxLines: 1,
      overflow: TextOverflow.ellipsis,
      style: theme.textTheme.bodySmall?.copyWith(
        color: online ? colors.primary : colors.onSurfaceVariant,
      ),
    );
    return LayoutBuilder(
      builder: (context, constraints) {
        final inline =
            wide &&
            widget.group &&
            widget.threadId == null &&
            constraints.maxWidth > 380 &&
            MediaQuery.textScalerOf(context).scale(16) < 25;
        return Row(
          children: [
            if (constraints.maxWidth > 180 && (wide || !widget.group)) ...[
              if (!widget.group && widget.threadId == null)
                WaddleAvatar(name: widget.title, size: 36, online: online)
              else
                Icon(
                  widget.threadId != null
                      ? Icons.forum_outlined
                      : _isGroupDm
                      ? Icons.group_outlined
                      : Icons.chat_bubble_outline_rounded,
                  size: 22,
                  color: colors.onSurfaceVariant,
                ),
              const SizedBox(width: 10),
            ],
            if (inline) ...[
              Flexible(child: title),
              const SizedBox(width: 12),
              Flexible(child: caption),
            ] else
              Expanded(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [title, caption],
                ),
              ),
          ],
        );
      },
    );
  }

  Widget _dayLabel(DateTime date) {
    final now = DateTime.now();
    final today = DateTime(now.year, now.month, now.day);
    final day = DateTime(date.year, date.month, date.day);
    final label = day == today
        ? 'Today'
        : day == today.subtract(const Duration(days: 1))
        ? 'Yesterday'
        : MaterialLocalizations.of(context).formatMediumDate(date);
    final colors = Theme.of(context).colorScheme;
    return LayoutBuilder(
      builder: (context, constraints) => Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 12),
        child: Row(
          children: [
            Expanded(child: Divider(color: colors.outlineVariant)),
            ConstrainedBox(
              constraints: BoxConstraints(maxWidth: constraints.maxWidth * .6),
              child: Padding(
                padding: const EdgeInsets.symmetric(horizontal: 10),
                child: Text(
                  label,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: Theme.of(context).textTheme.labelSmall?.copyWith(
                    fontWeight: FontWeight.w600,
                    color: colors.onSurfaceVariant,
                  ),
                ),
              ),
            ),
            Expanded(child: Divider(color: colors.outlineVariant)),
          ],
        ),
      ),
    );
  }

  Widget _unreadDivider(Map<String, dynamic> message) {
    final theme = Theme.of(context);
    final accent = theme.colorScheme.primary;
    final line = Expanded(child: Divider(color: accent.withValues(alpha: .48)));
    return Padding(
      key: ValueKey('unread-divider:${message['id']}'),
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 10),
      child: Row(
        children: [
          line,
          Padding(
            padding: const EdgeInsets.symmetric(horizontal: 12),
            child: Text(
              'New messages',
              style: theme.textTheme.labelMedium?.copyWith(color: accent),
            ),
          ),
          line,
        ],
      ),
    );
  }

  bool _sameDay(DateTime? one, DateTime? two) =>
      one != null &&
      two != null &&
      one.year == two.year &&
      one.month == two.month &&
      one.day == two.day;

  String? _senderIdentity(Map<String, dynamic> message) {
    for (final key in ['authorJid', 'senderJid', 'senderId', 'from']) {
      final value = _str(message[key]).trim();
      if (value.isNotEmpty) {
        return '$key:$value';
      }
    }
    final own = _str(widget.bridge.session['jid']);
    return message['mine'] == true && own.isNotEmpty ? 'authorJid:$own' : null;
  }

  bool _groupBoundary(Map<String, dynamic> message) =>
      message['isCallRow'] == true ||
      message['system'] == true ||
      message['isSystem'] == true ||
      message['deleted'] == true ||
      ['system', 'call'].contains(message['kind']);

  bool _continuesGroup(
    Map<String, dynamic> message,
    Map<String, dynamic>? previous, {
    required bool social,
  }) {
    if (previous == null ||
        _groupBoundary(message) ||
        _groupBoundary(previous) ||
        (social ? previous['unreadDivider'] : message['unreadDivider']) ==
            true) {
      return false;
    }
    final identity = _senderIdentity(message);
    final when = _date(message);
    final prior = _date(previous);
    return identity != null &&
        identity == _senderIdentity(previous) &&
        _sameDay(when, prior) &&
        when!.difference(prior!).inMinutes.abs() < 5;
  }

  Widget _message(Map<String, dynamic> message, bool grouped, bool wide) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final desktopActions = wide && _desktopKeyboard;
    final mine = message['mine'] == true;
    final deleted = message['deleted'] == true;
    final actionable = !deleted && message['pending'] != true;
    final hasActions =
        actionable ||
        message['pending'] == true ||
        message['safetyScores'] != null;
    final author = _str(message['author'], mine ? 'You' : 'Unknown');
    final date = _date(message);
    final time = date == null
        ? ''
        : MaterialLocalizations.of(
            context,
          ).formatTimeOfDay(TimeOfDay.fromDateTime(date));
    final reactions = _maps(message['reactions']);
    final thread = _str(
      message['threadTargetId'],
      _str(message['threadId'], _str(message['id'])),
    );
    final threads = _maps(
      _data['threads'],
    ).where((value) => value['threadId'] == thread).toList();
    final replyCount =
        (message['replyCount'] as num?)?.toInt() ??
        (threads.isEmpty
            ? 0
            : (threads.first['replyCount'] as num? ?? 0).toInt());
    final pinned =
        message['pinned'] == true ||
        (_data['pinnedIds'] as List? ?? const []).contains(message['id']);
    final actions = IconButton(
      tooltip: grouped && time.isNotEmpty
          ? 'Message actions · $time'
          : 'Message actions',
      onPressed: () => _actions(message),
      icon: Icon(
        Icons.more_horiz_rounded,
        size: 18,
        color: colors.onSurfaceVariant.withValues(alpha: .78),
      ),
    );
    return _MessageFrame(
      key: ValueKey(message['presentationId'] ?? message['id']),
      wide: desktopActions,
      timeInGutter: grouped ? time : '',
      actions: [
        if (actionable) ...[
          IconButton(
            tooltip: 'Reply',
            icon: const Icon(Icons.reply_rounded),
            onPressed: () => _replyTo(message),
          ),
          if (widget.threadId == null)
            IconButton(
              tooltip: 'Reply in thread',
              icon: const Icon(Icons.forum_outlined),
              onPressed: () => _thread(thread),
            ),
        ],
        if (hasActions) actions,
      ],
      padding: EdgeInsets.fromLTRB(
        wide ? 16 : 8,
        grouped ? 0 : 12,
        wide ? 16 : 4,
        grouped ? 2 : 5,
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SizedBox(
            width: wide ? 40 : 48,
            height: grouped ? 24 : (desktopActions ? 40 : 48),
            child: grouped
                ? null
                : Semantics(
                    label: 'Profile of $author',
                    button: true,
                    child: InkWell(
                      borderRadius: BorderRadius.circular(16),
                      onTap: () => _profile(message),
                      child: Align(
                        alignment: Alignment.topCenter,
                        child: _authorAvatar(message, author, mine),
                      ),
                    ),
                  ),
          ),
          SizedBox(width: wide ? 12 : 6),
          Expanded(
            child: GestureDetector(
              behavior: HitTestBehavior.opaque,
              onLongPress: hasActions ? () => _actions(message) : null,
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  if (!grouped)
                    Padding(
                      key: ValueKey('message-header:${message['id']}'),
                      padding: const EdgeInsets.only(bottom: 2),
                      child: Wrap(
                        crossAxisAlignment: WrapCrossAlignment.center,
                        spacing: 8,
                        children: [
                          GestureDetector(
                            excludeFromSemantics: true,
                            onTap: () => _profile(message),
                            child: Text(
                              author,
                              style: theme.textTheme.bodyLarge?.copyWith(
                                fontWeight: FontWeight.w700,
                                color: mine ? colors.primary : colors.onSurface,
                              ),
                            ),
                          ),
                          if (message['isRemoteAuthor'] == true &&
                              message['authorHost'] is String)
                            RemoteHostBadge(
                              host: message['authorHost'] as String,
                              compact: true,
                            ),
                          if (time.isNotEmpty)
                            Text(
                              time,
                              style: theme.textTheme.labelSmall?.copyWith(
                                fontWeight: FontWeight.w400,
                                color: colors.onSurfaceVariant,
                              ),
                            ),
                          if (message['edited'] == true)
                            Text(
                              'edited',
                              style: theme.textTheme.labelSmall?.copyWith(
                                color: colors.onSurfaceVariant,
                              ),
                            ),
                          if (pinned)
                            Tooltip(
                              message: 'Pinned message',
                              child: Icon(
                                Icons.push_pin_rounded,
                                size: 12,
                                color: colors.primary,
                              ),
                            ),
                        ],
                      ),
                    ),
                  if (message['replyTo'] != null && !deleted)
                    Container(
                      margin: const EdgeInsets.only(top: 2, bottom: 6),
                      padding: const EdgeInsets.symmetric(
                        horizontal: 8,
                        vertical: 5,
                      ),
                      decoration: BoxDecoration(
                        color: colors.secondary.withValues(alpha: .09),
                        border: BorderDirectional(
                          start: BorderSide(color: colors.secondary, width: 3),
                        ),
                        borderRadius: BorderRadius.circular(6),
                      ),
                      child: Row(
                        children: [
                          Icon(
                            Icons.reply_rounded,
                            size: 15,
                            color: colors.secondary,
                          ),
                          const SizedBox(width: 6),
                          Expanded(
                            child: Text(
                              '${_str((message['replyPreview'] as Map?)?['author'], 'Reply')} · ${_str((message['replyPreview'] as Map?)?['body'])}',
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: theme.textTheme.bodySmall?.copyWith(
                                color: colors.onSurfaceVariant,
                              ),
                            ),
                          ),
                        ],
                      ),
                    ),
                  if (deleted)
                    Text(
                      'Message removed',
                      style: theme.textTheme.bodyMedium?.copyWith(
                        fontStyle: FontStyle.italic,
                        color: colors.onSurfaceVariant,
                      ),
                    )
                  else
                    _buildMessageContent(message),
                  if (message['pending'] == true ||
                      message['failed'] == true ||
                      message['rejected'] == true ||
                      message['queued'] == true)
                    Padding(
                      padding: const EdgeInsets.only(top: 4),
                      child: Wrap(
                        crossAxisAlignment: WrapCrossAlignment.center,
                        spacing: 5,
                        children: [
                          Icon(
                            message['failed'] == true ||
                                    message['rejected'] == true
                                ? Icons.error_outline
                                : Icons.schedule_rounded,
                            size: 12,
                            color: colors.onSurfaceVariant,
                          ),
                          Text(
                            message['queued'] == true
                                ? 'Queued · waiting for connection'
                                : message['failed'] == true ||
                                      message['rejected'] == true
                                ? (_str(message['rejectionReason']).isNotEmpty
                                      ? 'Not sent · ${_str(message['rejectionReason'])}'
                                      : 'Not sent')
                                : 'Sending…',
                            style: theme.textTheme.labelSmall?.copyWith(
                              color: colors.onSurfaceVariant,
                            ),
                          ),
                          if (message['failed'] == true)
                            TextButton(
                              onPressed: () => _command('conversation.retry', {
                                'localId': message['localId'],
                              }),
                              child: const Text('Retry'),
                            ),
                        ],
                      ),
                    ),
                  if (!deleted && message['scoreBadges'] is List)
                    Wrap(
                      spacing: 6,
                      children: [
                        for (final label
                            in (message['scoreBadges'] as List)
                                .whereType<String>())
                          ActionChip(
                            label: Text(label),
                            labelStyle: theme.textTheme.bodySmall?.copyWith(
                              color: label == 'Question'
                                  ? colors.secondary
                                  : colors.onSurfaceVariant,
                            ),
                            avatar: Icon(
                              label == 'Question'
                                  ? Icons.help_outline
                                  : Icons.shield_outlined,
                              size: 14,
                              color: label == 'Question'
                                  ? colors.secondary
                                  : colors.onSurfaceVariant,
                            ),
                            side: BorderSide.none,
                            backgroundColor: Colors.transparent,
                            padding: EdgeInsets.zero,
                            labelPadding: const EdgeInsetsDirectional.only(
                              end: 3,
                            ),
                            visualDensity: VisualDensity.compact,
                            materialTapTargetSize: desktopActions
                                ? MaterialTapTargetSize.shrinkWrap
                                : MaterialTapTargetSize.padded,
                            onPressed: () =>
                                _safetyScores(message['safetyScores']),
                          ),
                      ],
                    ),
                  if (!deleted && reactions.isNotEmpty)
                    Wrap(
                      spacing: 6,
                      runSpacing: 2,
                      children: [
                        for (final reaction in reactions)
                          FilterChip(
                            selected: reaction['mine'] == true,
                            showCheckmark: false,
                            backgroundColor: colors.surfaceContainerHigh,
                            selectedColor: colors.primary.withValues(
                              alpha: .14,
                            ),
                            side: BorderSide(
                              color: reaction['mine'] == true
                                  ? colors.primary.withValues(alpha: .48)
                                  : Colors.transparent,
                            ),
                            shape: const StadiumBorder(),
                            label: Text(
                              '${_str(reaction['emoji'])}  ${reaction['count'] ?? 0}',
                              style: theme.textTheme.labelMedium?.copyWith(
                                color: reaction['mine'] == true
                                    ? colors.primary
                                    : colors.onSurface,
                              ),
                            ),
                            onSelected: (_) =>
                                _command('conversation.reaction', {
                                  'targetId': message['id'],
                                  'emoji': reaction['emoji'],
                                }),
                          ),
                      ],
                    ),
                  if (!deleted && widget.threadId == null && replyCount > 0)
                    TextButton.icon(
                      style: TextButton.styleFrom(
                        padding: const EdgeInsets.symmetric(horizontal: 4),
                        foregroundColor: colors.primary,
                      ),
                      onPressed: () => _thread(thread),
                      icon: const Icon(
                        Icons.subdirectory_arrow_right_rounded,
                        size: 16,
                      ),
                      label: Text(
                        '$replyCount ${replyCount == 1 ? 'reply' : 'replies'}',
                      ),
                    ),
                ],
              ),
            ),
          ),
          if (!desktopActions && hasActions)
            SizedBox(width: 48, height: 48, child: actions),
        ],
      ),
    );
  }

  Widget _authorAvatar(Map<String, dynamic> message, String author, bool mine) {
    Widget avatar(Uint8List? bytes) =>
        WaddleAvatar(name: author, bytes: bytes, size: 36);
    final jid = _str(message['authorJid']);
    if (jid.isEmpty) {
      return avatar(null);
    }
    final ownAvatar = widget.bridge.topic('profile')['avatar'];
    if (jid == widget.bridge.session['jid'] && ownAvatar is Uint8List) {
      return avatar(ownAvatar);
    }
    final cached = _avatarBytes[jid];
    if (cached != null || !_connected || _avatarFailed.contains(jid)) {
      return avatar(cached);
    }
    return FutureBuilder<Uint8List?>(
      future: _avatarPending.putIfAbsent(jid, () async {
        final epoch = _avatarEpoch;
        try {
          final value = await widget.bridge.invokeQuiet('profile.avatarBytes', {
            'jid': jid,
          });
          final bytes = value is Uint8List
              ? value
              : value is List
              ? Uint8List.fromList(value.cast<int>())
              : null;
          if (epoch == _avatarEpoch && bytes != null) _avatarBytes[jid] = bytes;
          if (epoch == _avatarEpoch && bytes == null) _avatarFailed.add(jid);
          return epoch == _avatarEpoch ? bytes : null;
        } catch (_) {
          if (epoch == _avatarEpoch) _avatarFailed.add(jid);
          return null;
        } finally {
          if (epoch == _avatarEpoch) _avatarPending.remove(jid);
        }
      }),
      builder: (context, snapshot) => avatar(snapshot.data),
    );
  }

  void _syncMediaAccount() {
    final accountJid = widget.bridge.session['jid'] as String?;
    if (accountJid != _mediaAccountKey) {
      _mediaAccountKey = accountJid;
      _mediaConsent.clear();
    }
  }

  List<String> _mediaPref(String key) =>
      (widget.bridge.preferences[key] as List? ?? const [])
          .whereType<String>()
          .toList();

  ({bool withheld, MediaHost? host, MediaURLDigest digest}) _messageMediaStatus(
    Map<String, dynamic> message,
  ) {
    _syncMediaAccount();
    final emptyDigest = MediaURLDigest.fromUrls();
    final accountJid = widget.bridge.session['jid'] as String?;
    if (accountJid == null ||
        !accountJid.contains('@') ||
        message['deleted'] == true ||
        message['is_retracted'] == true) {
      return (withheld: false, host: null, digest: emptyDigest);
    }
    final rawBody = _str(message['body']);
    final files = _maps(message['files']);
    final previews = _maps(message['linkPreviews']);
    final inlineImageUrl = files.isEmpty && isInlineImageUrl(rawBody)
        ? rawBody.trim()
        : null;
    final hasMediaFiles = files.any((f) => _isMediaMime(_str(f['mimeType'])));
    final hasPreviewMedia = previews.any(
      (p) =>
          _str(p['imageUrl'], _str(p['image_url'])).isNotEmpty ||
          _str(p['videoUrl'], _str(p['video_url'])).isNotEmpty ||
          _str(p['embedUrl'], _str(p['embed_url'])).isNotEmpty,
    );
    if (inlineImageUrl == null && !hasMediaFiles && !hasPreviewMedia) {
      return (withheld: false, host: null, digest: emptyDigest);
    }
    final decision =
        RemoteMediaPolicy(
          disabledServers: _mediaPref('mediaDisabledServers'),
          disabledConversations: _mediaPref('mediaDisabledConversations'),
        ).decision(
          conversationJid: widget.jid,
          isLocalEcho:
              message['isLocalEcho'] == true || message['pending'] == true,
          isEdited: message['edited'] == true,
        );
    final digest = MediaURLDigest.fromMessage(
      message,
      inlineImageUrl: inlineImageUrl,
    );
    if (decision.isAllowed ||
        _mediaConsent.isAllowed(widget.jid, message, digest)) {
      return (withheld: false, host: null, digest: digest);
    }
    return (withheld: true, host: decision.host, digest: digest);
  }

  bool get _channelMediaOn => !_mediaPref(
    'mediaDisabledConversations',
  ).contains(widget.jid.split('/').first.trim().toLowerCase());

  MediaHost get _mediaServer =>
      MediaHost(widget.jid.split('/').first.split('@').last).server;

  bool get _serverMediaOn =>
      !_mediaPref('mediaDisabledServers').contains(_mediaServer.canonical);

  Future<void> _setMediaEnabled(String key, String entry, bool on) async {
    final next = _mediaPref(key)..remove(entry);
    if (!on) next.add(entry);
    await _command('preferences.set', {'key': key, 'value': next});
  }

  Widget _buildMessageContent(Map<String, dynamic> message) {
    if (message['isCallRow'] == true) {
      return _callRow(message);
    }
    final mediaStatus = _messageMediaStatus(message);
    final files = _maps(message['files']);
    final previews = _maps(message['linkPreviews']);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        if (_str(message['body']).isNotEmpty)
          ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 680),
            child: _richBody(
              message,
              allowInlineMedia: !mediaStatus.withheld,
              previewUrls: previews
                  .map((preview) => _str(preview['url']))
                  .toSet(),
            ),
          ),
        if (mediaStatus.withheld)
          RemoteMediaGateCard(
            host: mediaStatus.host?.canonical,
            onAllowOnce: () => setState(
              () => _mediaConsent.grantMessage(
                widget.jid,
                message,
                mediaStatus.digest,
              ),
            ),
          ),
        for (final file in files)
          if (!mediaStatus.withheld || !_isMediaMime(_str(file['mimeType'])))
            _attachment(message, file),
        for (final preview in previews)
          _linkPreview(preview, allowMedia: !mediaStatus.withheld),
      ],
    );
  }

  bool _isMediaMime(String mime) {
    final lower = mime.toLowerCase();
    return lower.startsWith('image/') ||
        lower.startsWith('video/') ||
        lower.startsWith('audio/');
  }

  String? _fileUrl(Map<String, dynamic> file) {
    final value = _str(file['url'], _str(file['downloadUrl'])).trim();
    return value.isEmpty ? null : value;
  }

  int? _fileSizeBytes(Map<String, dynamic> file) {
    final raw = file['size'] ?? file['sizeBytes'] ?? file['bytes'];
    if (raw is int) return raw;
    if (raw is num) return raw.toInt();
    if (raw is String) return int.tryParse(raw.trim());
    return null;
  }

  Future<void> _openAttachmentGallery(
    Map<String, dynamic> targetMessage,
    Map<String, dynamic> targetFile,
  ) async {
    String keyFor(Map<String, dynamic> msg, Map<String, dynamic> file) {
      final index = int.tryParse(_str(file['id'])) ?? -1;
      return '${widget.bridge.generation}/${widget.jid}/${msg['id']}/'
          '$index/${file['contentRevision'] ?? jsonEncode(file)}';
    }

    final targetKey = keyFor(targetMessage, targetFile);
    final items = <MediaGalleryItem>[];
    var initialIndex = 0;
    for (final msg in _maps(_data['messages'])) {
      if (_messageMediaStatus(msg).withheld) {
        continue;
      }
      for (final file in _maps(msg['files'])) {
        final mime = _str(file['mimeType']).toLowerCase();
        if (!mime.startsWith('image/')) {
          continue;
        }
        final key = keyFor(msg, file);
        if (key == targetKey) {
          initialIndex = items.length;
        }
        final index = int.tryParse(_str(file['id'])) ?? -1;
        final values = {
          'targetId': msg['id'],
          'fileId': file['id'],
          'index': index,
        };
        items.add(
          MediaGalleryItem(
            name: _str(file['name'], 'Image'),
            cacheKey: key,
            onOpen: () => unawaited(_command('conversation.fileOpen', values)),
            fetch: () async {
              final value = await widget.bridge.invokeQuiet(
                'conversation.fileBytes',
                {..._args, ...values},
              );
              if (value is Uint8List) return value;
              if (value is List) {
                return Uint8List.fromList(value.cast<int>());
              }
              throw StateError('Image bytes are unavailable.');
            },
          ),
        );
      }
    }
    if (items.isEmpty) {
      final index = int.tryParse(_str(targetFile['id'])) ?? -1;
      await _command('conversation.fileOpen', {
        'targetId': targetMessage['id'],
        'fileId': targetFile['id'],
        'index': index,
      });
      return;
    }
    if (!mounted) {
      return;
    }
    await showMediaGallery(
      context,
      items: items,
      initialIndex: initialIndex,
      cache: _images,
    );
  }

  Widget _attachment(Map<String, dynamic> message, Map<String, dynamic> file) {
    final name = _str(file['name'], 'Attachment');
    final mime = _str(file['mimeType']).toLowerCase();
    final index = int.tryParse(_str(file['id'])) ?? -1;
    final id =
        '${widget.bridge.generation}/${widget.jid}/${message['id']}/'
        '$index/${file['contentRevision'] ?? jsonEncode(file)}';
    final values = {
      'targetId': message['id'],
      'fileId': file['id'],
      'index': index,
    };
    final url = _fileUrl(file);
    final sizeBytes = _fileSizeBytes(file);
    final encrypted = file['encrypted'] == true;
    final Widget content;
    if (mime.startsWith('image/')) {
      content = InkWell(
        onTap: () => unawaited(_openAttachmentGallery(message, file)),
        child: Semantics(
          label: name,
          image: true,
          child: ConstrainedBox(
            constraints: const BoxConstraints(minWidth: 48, minHeight: 48),
            child: ClipRRect(
              borderRadius: BorderRadius.circular(12),
              child: VerifiedImage(
                key: ValueKey(id),
                name: name,
                cache: _images,
                cacheKey: id,
                connected: _connected,
                onOpen: () => _command('conversation.fileOpen', values),
                fetch: () async {
                  final value = await widget.bridge.invokeQuiet(
                    'conversation.fileBytes',
                    {..._args, ...values},
                  );
                  if (value is Uint8List) return value;
                  if (value is List) {
                    return Uint8List.fromList(value.cast<int>());
                  }
                  throw StateError('Image bytes are unavailable.');
                },
              ),
            ),
          ),
        ),
      );
    } else if (mime.startsWith('video/')) {
      content = InlineVideoCard(
        name: name,
        url: url,
        encrypted: encrypted,
        sizeBytes: sizeBytes,
        onOpenExternal: () =>
            unawaited(_command('conversation.fileOpen', values)),
      );
    } else if (mime.startsWith('audio/')) {
      content = InlineAudioCard(
        name: name,
        url: url,
        encrypted: encrypted,
        sizeBytes: sizeBytes,
        onOpenExternal: () =>
            unawaited(_command('conversation.fileOpen', values)),
      );
    } else {
      content = DocumentAttachmentCard(
        name: name,
        mimeType: _str(file['mimeType']),
        encrypted: encrypted,
        sizeBytes: sizeBytes,
        onOpen: () => unawaited(_command('conversation.fileOpen', values)),
      );
    }
    return Padding(padding: const EdgeInsets.only(top: 8), child: content);
  }

  Widget _callRow(Map<String, dynamic> message) {
    final call = message['call'] is Map ? message['call'] as Map : const {};
    final ended = message['callEnded'] is Map
        ? message['callEnded'] as Map
        : null;
    final video = (call['media'] as List? ?? []).contains('video');
    final duration = _str(
      ended?['duration'],
    ).replaceFirst('PT', '').toLowerCase();
    return ListTile(
      contentPadding: EdgeInsets.zero,
      leading: Icon(
        ended == null
            ? (video ? Icons.videocam_outlined : Icons.call_outlined)
            : Icons.call_end_outlined,
      ),
      title: Text(
        ended != null
            ? 'Call ended'
            : video
            ? 'Video call'
            : 'Audio call',
      ),
      subtitle: ended == null ? null : Text(duration),
      onTap: widget.threadId == null
          ? () => _thread(
              _str(
                message['threadTargetId'],
                _str(message['threadId'], _str(message['id'])),
              ),
            )
          : null,
      trailing: widget.threadId == null
          ? const Icon(Icons.forum_outlined)
          : null,
    );
  }

  Widget _linkPreview(Map<String, dynamic> preview, {bool allowMedia = true}) {
    final imageUrl = allowMedia
        ? _str(preview['imageUrl'], _str(preview['image_url'])).trim()
        : '';
    final safeImageUrl = isSafeHttpsUrl(imageUrl) ? imageUrl : '';
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final url = _str(preview['url']);
    final host = Uri.tryParse(url)?.host ?? '';
    return Padding(
      padding: const EdgeInsets.only(top: 8),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 460),
        child: Material(
          color: colors.surfaceContainerHigh,
          borderRadius: BorderRadius.circular(16),
          clipBehavior: Clip.antiAlias,
          child: InkWell(
            onTap: () => _command('link.open', {'url': url}),
            child: Padding(
              padding: const EdgeInsets.all(14),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Expanded(
                        child: Text(
                          host,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: theme.textTheme.labelMedium?.copyWith(
                            color: colors.secondary,
                          ),
                        ),
                      ),
                      const SizedBox(width: 6),
                      Icon(
                        Icons.open_in_new_rounded,
                        size: 16,
                        color: colors.secondary,
                      ),
                    ],
                  ),
                  const SizedBox(height: 6),
                  if (safeImageUrl.isNotEmpty)
                    ClipRRect(
                      borderRadius: BorderRadius.circular(8),
                      child: Image.network(
                        safeImageUrl,
                        width: double.infinity,
                        height: 132,
                        fit: BoxFit.cover,
                        errorBuilder: (_, error, stack) =>
                            const SizedBox.shrink(),
                      ),
                    ),
                  Text(
                    _str(preview['title'], url),
                    style: theme.textTheme.titleSmall,
                    maxLines: 2,
                    overflow: TextOverflow.ellipsis,
                  ),
                  if (preview['description'] != null)
                    Text(
                      _str(preview['description']),
                      style: theme.textTheme.bodySmall,
                      maxLines: 3,
                      overflow: TextOverflow.ellipsis,
                    ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildPlainTextBody(String body) {
    final style = Theme.of(context).textTheme.bodyLarge;
    final listPattern = RegExp(r'^(\s*)([*+-]|\d+\.)\s+(.*)$');
    final lines = body.split('\n');
    if (!lines.any(listPattern.hasMatch)) {
      return SelectableText(body, style: style);
    }
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        for (final line in lines)
          if (listPattern.firstMatch(line) case final match?)
            Padding(
              padding: EdgeInsets.only(
                left: (match.group(1)!.length ~/ 2) * 12.0,
                bottom: 2,
              ),
              child: Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  SizedBox(
                    width: 24,
                    child: Text(
                      RegExp(r'^\d+\.$').hasMatch(match.group(2)!)
                          ? match.group(2)!
                          : '•',
                      style: style,
                    ),
                  ),
                  Expanded(
                    child: SelectableText(match.group(3)!, style: style),
                  ),
                ],
              ),
            )
          else if (line.isEmpty)
            const SizedBox(height: 6)
          else
            SelectableText(line, style: style),
      ],
    );
  }

  Widget _richBody(
    Map<String, dynamic> message, {
    required Set<String> previewUrls,
    bool allowInlineMedia = true,
  }) {
    final body = _str(message['body']);
    final spans = _maps(message['markup']);
    final mentions = _maps(message['mentions']);
    final files = _maps(message['files']);
    if (spans.isEmpty && mentions.isEmpty) {
      if (files.isEmpty && allowInlineMedia && isInlineImageUrl(body)) {
        return InkWell(
          onTap: () => _command('link.open', {'url': body.trim()}),
          child: ClipRRect(
            borderRadius: BorderRadius.circular(12),
            child: Image.network(
              body.trim(),
              height: 220,
              fit: BoxFit.contain,
              semanticLabel: 'Shared image',
              errorBuilder: (_, error, stack) => SelectableText(
                body,
                style: Theme.of(context).textTheme.bodyLarge,
              ),
            ),
          ),
        );
      }
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _buildPlainTextBody(body),
          _bodyLinks(body, spans, previewUrls),
        ],
      );
    }
    final runes = body.runes.toList();
    final boundaries = <int>{0, runes.length};
    for (final span in spans) {
      boundaries.add(
        ((span['start'] ?? span['begin'] ?? 0) as num)
            .toInt()
            .clamp(0, runes.length)
            .toInt(),
      );
      boundaries.add(
        ((span['end'] ?? 0) as num).toInt().clamp(0, runes.length).toInt(),
      );
    }
    for (final mention in mentions) {
      boundaries.add((mention['start'] as num).toInt().clamp(0, runes.length));
      boundaries.add((mention['end'] as num).toInt().clamp(0, runes.length));
    }
    final ordered = boundaries.toList()..sort();
    final children = <TextSpan>[];
    for (var index = 0; index + 1 < ordered.length; index++) {
      final start = ordered[index];
      final end = ordered[index + 1];
      var style = const TextStyle();
      Map<String, dynamic>? mention;
      for (final candidate in mentions) {
        if ((candidate['start'] as num).toInt() <= start &&
            (candidate['end'] as num).toInt() >= end) {
          mention = candidate;
        }
      }
      for (final span in spans) {
        final begin = ((span['start'] ?? span['begin'] ?? 0) as num).toInt();
        final finish = ((span['end'] ?? 0) as num).toInt();
        if (begin > start || finish < end) {
          continue;
        }
        switch (_str(span['kind'], _str(span['type'])).toLowerCase()) {
          case 'strong':
          case 'bold':
            style = style.merge(const TextStyle(fontWeight: FontWeight.bold));
          case 'emphasis':
          case 'italic':
            style = style.merge(const TextStyle(fontStyle: FontStyle.italic));
          case 'code':
          case 'code_block':
            style = style.merge(
              TextStyle(
                fontFamily: 'monospace',
                backgroundColor: Theme.of(
                  context,
                ).colorScheme.surfaceContainerHighest,
              ),
            );
          case 'strikethrough':
          case 'strike':
            style = style.merge(
              const TextStyle(decoration: TextDecoration.lineThrough),
            );
          case 'link':
            style = style.merge(
              TextStyle(
                color: Theme.of(context).colorScheme.primary,
                decoration: TextDecoration.underline,
              ),
            );
          case 'blockquote':
            style = style.merge(
              TextStyle(
                fontStyle: FontStyle.italic,
                color: Theme.of(context).colorScheme.onSurfaceVariant,
              ),
            );
        }
      }
      if (mention != null) {
        // One span per mention, on its first piece: the label replaces the
        // typed `@Name`, coloured and tappable (to the person's profile).
        if ((mention['start'] as num).toInt() != start) {
          continue;
        }
        final colors = Theme.of(context).colorScheme;
        final jid = _str(mention['jid']);
        final label = mention['label'] is String
            ? mention['label'] as String
            : String.fromCharCodes(
                runes.sublist(
                  start,
                  (mention['end'] as num).toInt().clamp(0, runes.length),
                ),
              );
        children.add(
          TextSpan(
            text: label,
            style: style.merge(
              TextStyle(
                color: colors.primary,
                fontWeight: FontWeight.w600,
                backgroundColor: colors.primary.withValues(alpha: 0.12),
              ),
            ),
            recognizer: jid.isEmpty
                ? null
                : _mentionRecognizer(
                    '${message['id']}:${mention['start']}:$jid',
                    () => _profile({'authorJid': jid, 'author': label}),
                  ),
          ),
        );
        continue;
      }
      children.add(
        TextSpan(
          text: String.fromCharCodes(runes.sublist(start, end)),
          style: style,
        ),
      );
    }
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        SelectableText.rich(
          TextSpan(children: children),
          style: Theme.of(context).textTheme.bodyLarge,
        ),
        _bodyLinks(body, spans, previewUrls),
      ],
    );
  }

  final _mentionRecognizers = <String, TapGestureRecognizer>{};

  TapGestureRecognizer _mentionRecognizer(String key, VoidCallback onTap) =>
      (_mentionRecognizers[key] ??= TapGestureRecognizer())..onTap = onTap;

  Widget _bodyLinks(
    String body,
    List<Map<String, dynamic>> spans,
    Set<String> previewUrls,
  ) {
    final urls =
        <String>{
          for (final match in RegExp(r'https?://[^\s<>]+').allMatches(body))
            match.group(0)!.replaceFirst(RegExp(r'[.,;!?)]+$'), ''),
          for (final span in spans)
            if (span['uri'] != null) _str(span['uri']),
        }.where((url) {
          if (previewUrls.contains(url)) return false;
          final uri = Uri.tryParse(url);
          return uri != null &&
              (uri.scheme == 'https' || uri.scheme == 'http') &&
              uri.host.isNotEmpty;
        }).toList();
    if (urls.isEmpty) {
      return const SizedBox.shrink();
    }
    return Padding(
      padding: const EdgeInsets.only(top: 6),
      child: Wrap(
        spacing: 6,
        runSpacing: 4,
        children: [
          for (final url in urls)
            ActionChip(
              avatar: const Icon(Icons.open_in_new, size: 16),
              label: Text(Uri.parse(url).host),
              tooltip: url,
              onPressed: () => _command('link.open', {'url': url}),
            ),
        ],
      ),
    );
  }

  Future<void> _safetyScores(dynamic value) async {
    final details = value is Map ? value : <String, dynamic>{};
    await showDialog<void>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('Safety scores'),
        content: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text('Automated scores attached by the room.'),
              if (details['modelVersion'] != null)
                Padding(
                  padding: const EdgeInsets.only(top: 8),
                  child: Text(
                    'Model: ${details['modelVersion']}',
                    style: Theme.of(context).textTheme.labelSmall,
                  ),
                ),
              for (final score in _maps(details['scores']))
                Padding(
                  padding: const EdgeInsets.only(top: 16),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Row(
                        children: [
                          Expanded(child: Text(_str(score['category']))),
                          Text(
                            '${(((score['probability'] as num?)?.toDouble() ?? 0) * 100).toStringAsFixed(1)}%',
                          ),
                        ],
                      ),
                      const SizedBox(height: 6),
                      LinearProgressIndicator(
                        value: ((score['probability'] as num?)?.toDouble() ?? 0)
                            .clamp(0.0, 1.0)
                            .toDouble(),
                      ),
                      if (score['taxonomyVersion'] != null)
                        Padding(
                          padding: const EdgeInsets.only(top: 4),
                          child: Text(
                            'Taxonomy: ${score['taxonomyVersion']}',
                            style: Theme.of(context).textTheme.labelSmall,
                          ),
                        ),
                    ],
                  ),
                ),
            ],
          ),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Close'),
          ),
        ],
      ),
    );
  }

  Widget _dropTarget(Widget composer) {
    if (kIsWeb || defaultTargetPlatform != TargetPlatform.linux) {
      return composer;
    }
    return DropTarget(
      enable: !_sending && _edit == null && _canRead,
      onDragEntered: (_) {
        if (_canRead) setState(() => _dragOverComposer = true);
      },
      onDragExited: (_) {
        if (_dragOverComposer) setState(() => _dragOverComposer = false);
      },
      onDragDone: (details) {
        if (!_canRead ||
            _route?.isCurrent != true ||
            _sending ||
            _edit != null) {
          return;
        }
        final paths = details.files
            .whereType<DropItemFile>()
            .map((file) => file.path)
            .where((path) => path.startsWith('/'));
        setState(() {
          _dragOverComposer = false;
          for (final path in paths) {
            if (!_droppedFiles.contains(path)) _droppedFiles.add(path);
          }
        });
      },
      child: DecoratedBox(
        position: DecorationPosition.foreground,
        decoration: BoxDecoration(
          border: _dragOverComposer
              ? Border.all(
                  color: Theme.of(context).colorScheme.primary,
                  width: 2,
                )
              : null,
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            if (_droppedFiles.isNotEmpty)
              Row(
                children: [
                  Expanded(
                    child: SingleChildScrollView(
                      scrollDirection: Axis.horizontal,
                      child: Row(
                        children: [
                          for (final path in _droppedFiles)
                            Padding(
                              padding: const EdgeInsets.symmetric(
                                horizontal: 4,
                              ),
                              child: InputChip(
                                label: Text(Uri.file(path).pathSegments.last),
                                onDeleted: _sending
                                    ? null
                                    : () => setState(
                                        () => _droppedFiles.remove(path),
                                      ),
                              ),
                            ),
                        ],
                      ),
                    ),
                  ),
                  TextButton(
                    onPressed: _sending || _edit != null
                        ? null
                        : _sendDroppedFiles,
                    child: const Text('Send files'),
                  ),
                ],
              ),
            composer,
          ],
        ),
      ),
    );
  }

  Future<void> _sendDroppedFiles() async {
    final generation = widget.bridge.generation;
    final jid = widget.jid;
    final thread = widget.threadId;
    bool current() =>
        mounted &&
        _canRead &&
        _route?.isCurrent == true &&
        widget.bridge.generation == generation &&
        widget.jid == jid &&
        widget.threadId == thread;
    for (final path in List.of(_droppedFiles)) {
      if (!current()) return;
      final uri = Uri.file(path);
      final accepted = await _sendImmediate('conversation.dropFile', {
        'uri': uri.toString(),
        'name': uri.pathSegments.last,
        'generation': generation,
      });
      if (!current() || accepted != true) return;
      setState(() => _droppedFiles.remove(path));
    }
  }

  bool get _desktopKeyboard => switch (Theme.of(context).platform) {
    TargetPlatform.linux ||
    TargetPlatform.macOS ||
    TargetPlatform.windows => true,
    _ => false,
  };

  KeyEventResult _composerKey(FocusNode node, KeyEvent event) {
    if (!_desktopKeyboard ||
        (event.logicalKey != LogicalKeyboardKey.enter &&
            event.logicalKey != LogicalKeyboardKey.numpadEnter) ||
        HardwareKeyboard.instance.isShiftPressed ||
        HardwareKeyboard.instance.isControlPressed ||
        HardwareKeyboard.instance.isAltPressed ||
        HardwareKeyboard.instance.isMetaPressed ||
        !_draft.value.composing.isCollapsed) {
      return KeyEventResult.ignored;
    }
    if (event is KeyDownEvent) unawaited(_send());
    return KeyEventResult.handled;
  }

  Widget _composer(double width) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final media = MediaQuery.of(context);
    final header = media.textScaler.scale(18) > 26 ? 88.0 : 56.0;
    final wide = width >= 600;
    final stacked = width < 370 || media.textScaler.scale(16) > 25;
    final available =
        (media.size.height -
                media.viewInsets.bottom -
                media.padding.vertical -
                header)
            .clamp(100.0, double.infinity)
            .toDouble();
    final editorMax = (available * .28).clamp(56.0, 136.0).toDouble();
    final extrasMax = (available - editorMax - (stacked ? 88 : 64))
        .clamp(0.0, 152.0)
        .toDouble();
    final hasContext = _reply != null || _edit != null;
    final canSpeak = _data['canSpeak'] != false;
    final showMentions =
        (_autocompleteKind == null || _autocompleteKind == '@') &&
        _mentions.isNotEmpty;
    final showOtherAutocomplete =
        _autocompleteKind != null &&
        _autocompleteKind != '@' &&
        _autocompleteItems.isNotEmpty;
    final editor = Focus(
      canRequestFocus: false,
      onKeyEvent: _composerKey,
      child: ClipRect(
        key: const ValueKey('composer-editor-clip'),
        child: ConstrainedBox(
          constraints: BoxConstraints(minHeight: 44, maxHeight: editorMax),
          child: TextField(
            controller: _draft,
            focusNode: _focus,
            enabled: canSpeak,
            autofocus: widget.focusComposer,
            minLines: 1,
            maxLines: 4,
            textCapitalization: TextCapitalization.sentences,
            keyboardType: TextInputType.multiline,
            style: theme.textTheme.bodyLarge?.copyWith(
              color: colors.onSurface,
              height: 1.4,
            ),
            contentInsertionConfiguration: ContentInsertionConfiguration(
              allowedMimeTypes: const ['image/*'],
              onContentInserted: (content) =>
                  _sendImmediate('conversation.insertContent', {
                    'uri': content.uri,
                    'mimeType': content.mimeType,
                    if (content.data != null) 'data': content.data,
                  }),
            ),
            decoration: InputDecoration(
              hintText: !canSpeak
                  ? "You don't have voice in this room"
                  : widget.threadId == null
                  ? 'Message ${widget.title}'
                  : 'Reply in thread',
              isDense: true,
              hintStyle: theme.textTheme.bodyLarge?.copyWith(
                color: colors.onSurfaceVariant,
              ),
              filled: false,
              border: InputBorder.none,
              enabledBorder: InputBorder.none,
              focusedBorder: InputBorder.none,
              contentPadding: const EdgeInsets.symmetric(
                horizontal: 8,
                vertical: 12,
              ),
            ),
          ),
        ),
      ),
    );
    return Container(
      key: const ValueKey('conversation-composer'),
      padding: EdgeInsets.fromLTRB(
        wide ? 24 : 12,
        8,
        wide ? 24 : 12,
        wide ? 20 : 12,
      ),
      color: colors.surface,
      child: ListenableBuilder(
        listenable: _focus,
        builder: (context, child) => AnimatedContainer(
          duration: const Duration(milliseconds: 150),
          decoration: BoxDecoration(
            color: colors.surfaceContainerHigh,
            borderRadius: BorderRadius.circular(24),
            border: Border.all(
              color: _focus.hasFocus
                  ? colors.primary
                  : colors.outlineVariant.withValues(alpha: .45),
            ),
          ),
          child: child,
        ),
        child: Material(
          color: Colors.transparent,
          borderRadius: BorderRadius.circular(24),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              if (hasContext ||
                  _composerPreview != null ||
                  showMentions ||
                  showOtherAutocomplete)
                ConstrainedBox(
                  constraints: BoxConstraints(maxHeight: extrasMax),
                  child: SingleChildScrollView(
                    child: Column(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        if (hasContext)
                          Padding(
                            padding: const EdgeInsets.only(left: 12),
                            child: Row(
                              children: [
                                Icon(
                                  _edit == null
                                      ? Icons.reply_rounded
                                      : Icons.edit_outlined,
                                  size: 16,
                                  color: colors.onSurfaceVariant,
                                ),
                                const SizedBox(width: 8),
                                Expanded(
                                  child: Text(
                                    _edit == null
                                        ? 'Replying to ${_str(_reply?['author'])} · ${_str(_reply?['body'])}'
                                        : 'Editing message · ${_str(_edit?['body'])}',
                                    maxLines: 1,
                                    overflow: TextOverflow.ellipsis,
                                    style: theme.textTheme.labelMedium
                                        ?.copyWith(
                                          color: colors.onSurfaceVariant,
                                        ),
                                  ),
                                ),
                                IconButton(
                                  style: IconButton.styleFrom(
                                    minimumSize: const Size(48, 48),
                                  ),
                                  tooltip:
                                      'Cancel ${_edit == null ? 'reply' : 'edit'}',
                                  onPressed: () => setState(() {
                                    _reply = null;
                                    _edit = null;
                                  }),
                                  icon: const Icon(
                                    Icons.close_rounded,
                                    size: 18,
                                  ),
                                ),
                              ],
                            ),
                          ),
                        if (_composerPreview != null)
                          ListTile(
                            key: const ValueKey('composer-link-preview'),
                            dense: true,
                            leading:
                                isSafeHttpsUrl(
                                  _str(_composerPreview!['imageUrl']),
                                )
                                ? ClipRRect(
                                    borderRadius: BorderRadius.circular(6),
                                    child: Image.network(
                                      _str(
                                        _composerPreview!['imageUrl'],
                                      ).trim(),
                                      width: 40,
                                      height: 40,
                                      fit: BoxFit.cover,
                                      errorBuilder: (_, error, stack) =>
                                          const Icon(Icons.link_rounded),
                                    ),
                                  )
                                : const Icon(Icons.link_rounded),
                            title: Text(
                              _str(
                                _composerPreview!['title'],
                                _str(_composerPreview!['url']),
                              ),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                            subtitle: Text(
                              _str(
                                _composerPreview!['description'],
                                _str(
                                  _composerPreview!['siteName'],
                                  _str(_composerPreview!['url']),
                                ),
                              ),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                            trailing: IconButton(
                              tooltip: 'Dismiss preview',
                              icon: const Icon(Icons.close_rounded, size: 18),
                              onPressed: () => setState(() {
                                _dismissedPreviewUrl = _previewUrl;
                                _composerPreview = null;
                              }),
                            ),
                          ),
                        if (showMentions) ...[
                          for (final person in _mentions)
                            ListTile(
                              leading: WaddleAvatar(
                                name: _str(person['name'], _str(person['jid'])),
                                size: 32,
                              ),
                              title: Text(
                                _str(person['name'], _str(person['jid'])),
                              ),
                              subtitle: Text(_str(person['jid'])),
                              onTap: () => _insertMention(person),
                            ),
                        ],
                        if (showOtherAutocomplete) ...[
                          for (final item in _autocompleteItems)
                            if (_autocompleteKind == '#')
                              ListTile(
                                dense: true,
                                leading: const Icon(Icons.tag_rounded),
                                title: Text('#${_str(item['name'])}'),
                                subtitle: Text(_str(item['jid'])),
                                onTap: () => _insertAutocompleteItem(
                                  '#',
                                  '#${_str(item['name'])} ',
                                ),
                              )
                            else if (_autocompleteKind == '/')
                              ListTile(
                                dense: true,
                                leading: const Icon(Icons.terminal_rounded),
                                title: Text('/${_str(item['name'])}'),
                                subtitle: Text(_str(item['description'])),
                                onTap: () => _insertAutocompleteItem(
                                  '/',
                                  '/${_str(item['name'])} ',
                                ),
                              )
                            else if (_autocompleteKind == ':')
                              ListTile(
                                dense: true,
                                leading: Text(
                                  _str(item['emoji']),
                                  style: const TextStyle(fontSize: 22),
                                ),
                                title: Text(':${_str(item['shortcode'])}:'),
                                subtitle: _str(item['name']).isEmpty
                                    ? null
                                    : Text(_str(item['name'])),
                                onTap: () => _insertAutocompleteItem(
                                  ':',
                                  '${_str(item['emoji'])} ',
                                ),
                              ),
                        ],
                      ],
                    ),
                  ),
                ),
              if (stacked)
                Padding(
                  padding: const EdgeInsets.fromLTRB(6, 4, 6, 0),
                  child: SizedBox(width: double.infinity, child: editor),
                ),
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 4, vertical: 3),
                child: Row(
                  children: [
                    IconButton(
                      tooltip: 'Attach encrypted file',
                      color: colors.primary,
                      icon: const Icon(Icons.add_rounded),
                      onPressed: _sending || !canSpeak
                          ? null
                          : () => _sendImmediate('conversation.attach'),
                    ),
                    if (!stacked) Expanded(child: editor) else const Spacer(),
                    if (wide)
                      PopupMenuButton<String>(
                        tooltip: 'Format message',
                        enabled: canSpeak,
                        icon: const Icon(Icons.text_format_rounded),
                        onSelected: _composerAction,
                        itemBuilder: (_) => [
                          _menuItem('bold', 'Bold', Icons.format_bold),
                          _menuItem('italic', 'Italic', Icons.format_italic),
                          _menuItem('code', 'Code', Icons.code_rounded),
                          _menuItem(
                            'strike',
                            'Strikethrough',
                            Icons.strikethrough_s,
                          ),
                        ],
                      ),
                    if (wide || stacked || width >= 410)
                      IconButton(
                        tooltip: 'Insert emoji',
                        icon: const Icon(
                          Icons.sentiment_satisfied_alt_outlined,
                        ),
                        onPressed: canSpeak ? _pickEmoji : null,
                      ),
                    if (wide && widget.group)
                      IconButton(
                        tooltip: 'Mention someone',
                        icon: const Icon(Icons.alternate_email),
                        onPressed: canSpeak
                            ? () => _insertComposerText('@', separateWord: true)
                            : null,
                      ),
                    if (wide)
                      IconButton(
                        tooltip: 'Run a command',
                        icon: const Icon(Icons.terminal_outlined),
                        onPressed: canSpeak
                            ? () => _composerAction('slash')
                            : null,
                      ),
                    PopupMenuButton<String>(
                      tooltip: 'More message options',
                      enabled: canSpeak,
                      icon: const Icon(Icons.more_horiz_rounded),
                      onSelected: _composerAction,
                      itemBuilder: (context) => [
                        if (!wide && !stacked && width < 410)
                          _menuItem(
                            'emoji',
                            'Insert emoji',
                            Icons.sentiment_satisfied_alt_outlined,
                          ),
                        _menuItem(
                          'stickers',
                          'Stickers',
                          Icons.emoji_emotions_outlined,
                        ),
                        _menuItem('gifs', 'GIFs', Icons.gif_box_outlined),
                        _menuItem('bold', 'Bold', Icons.format_bold),
                        _menuItem('italic', 'Italic', Icons.format_italic),
                        _menuItem('code', 'Code', Icons.code_rounded),
                        _menuItem(
                          'strike',
                          'Strikethrough',
                          Icons.strikethrough_s,
                        ),
                        _menuItem(
                          'paste',
                          'Paste image',
                          Icons.content_paste_rounded,
                        ),
                        _menuItem(
                          'slash',
                          'Slash commands',
                          Icons.terminal_rounded,
                        ),
                      ],
                    ),
                    ValueListenableBuilder<TextEditingValue>(
                      valueListenable: _draft,
                      builder: (context, value, _) => IconButton.filled(
                        tooltip: _edit == null ? 'Send message' : 'Save edit',
                        onPressed:
                            _sending || !canSpeak || value.text.trim().isEmpty
                            ? null
                            : _send,
                        style: IconButton.styleFrom(
                          minimumSize: const Size(48, 48),
                          disabledBackgroundColor: colors.onSurface.withValues(
                            alpha: .08,
                          ),
                          shape: const CircleBorder(),
                        ),
                        icon: _sending
                            ? SizedBox(
                                width: 18,
                                height: 18,
                                child: CircularProgressIndicator(
                                  strokeWidth: 2,
                                  color: colors.onPrimary,
                                ),
                              )
                            : Icon(
                                _edit == null
                                    ? Icons.arrow_upward_rounded
                                    : Icons.check_rounded,
                              ),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Future<void> _pickEmoji() async {
    final generation = widget.bridge.generation;
    final value = _draft.value;
    final selection = value.selection;
    final picked = await showDialog<String>(
      context: context,
      useRootNavigator: false,
      builder: (_) => const ComposerEmojiPicker(),
    );
    if (!mounted ||
        generation != widget.bridge.generation ||
        _route?.isCurrent != true) {
      return;
    }
    if (picked != null) {
      // Opening a picker can collapse the text selection when the editor loses focus.
      if (_draft.text == value.text && selection.isValid) {
        _draft.selection = selection;
      }
      _insertComposerText(picked);
    } else {
      _focus.requestFocus();
    }
  }

  void _insertComposerText(String insert, {bool separateWord = false}) {
    final value = _draft.value;
    final selection = value.selection;
    final start = selection.isValid ? selection.start : value.text.length;
    final end = selection.isValid ? selection.end : start;
    if (separateWord && start > 0 && value.text[start - 1].trim().isNotEmpty) {
      insert = ' $insert';
    }
    _draft.value = value
        .replaced(TextRange(start: start, end: end), insert)
        .copyWith(
          selection: TextSelection.collapsed(offset: start + insert.length),
          composing: TextRange.empty,
        );
    _focus.requestFocus();
  }

  Future<void> _composerAction(String action) async {
    if (_edit != null && ['stickers', 'gifs', 'paste'].contains(action)) {
      setState(
        () => _error =
            'Finish or cancel your edit before sending a file, GIF, or sticker.',
      );
      return;
    }
    switch (action) {
      case 'emoji':
        await _pickEmoji();
      case 'stickers':
        await _stickerPicker();
      case 'bold':
        _format('**');
      case 'italic':
        _format('*');
      case 'code':
        _format('`');
      case 'strike':
        _format('~~');
      case 'gifs':
        await _gifPicker();
      case 'slash':
        await _slashCommands();
      case 'paste':
        final pasted = await _sendImmediate('conversation.pasteImage');
        if (mounted && pasted == false) {
          ScaffoldMessenger.of(context).showSnackBar(
            const SnackBar(content: Text('Clipboard has no image.')),
          );
        }
    }
  }

  void _format(String marker) {
    final selection = _draft.selection;
    final text = _draft.text;
    final start = selection.start.clamp(0, text.length).toInt();
    final end = selection.end.clamp(start, text.length).toInt();
    final selected = text.substring(start, end);
    final preservedMentions = <Map<String, dynamic>>[];
    for (final ref in _mentionRefs) {
      final refStart = ref['start'] as int;
      final refEnd = ref['end'] as int;
      if (refEnd <= start) {
        preservedMentions.add(Map<String, dynamic>.from(ref));
      } else if (end <= refStart) {
        preservedMentions.add({
          ...ref,
          'start': refStart + marker.length * 2,
          'end': refEnd + marker.length * 2,
        });
      } else if (start <= refStart && refEnd <= end) {
        preservedMentions.add({
          ...ref,
          'start': refStart + marker.length,
          'end': refEnd + marker.length,
        });
      }
    }
    _draft.value = TextEditingValue(
      text: text.replaceRange(start, end, '$marker$selected$marker'),
      selection: TextSelection(
        baseOffset: start + marker.length,
        extentOffset: end + marker.length,
      ),
    );
    _mentionRefs
      ..clear()
      ..addAll(preservedMentions);
    _saveMentions();
    _focus.requestFocus();
  }

  void _replyTo(Map<String, dynamic> message) {
    setState(() {
      _reply = message;
      _edit = null;
    });
    _focus.requestFocus();
  }

  Future<void> _actions(Map<String, dynamic> message) async {
    final mutable = message['deleted'] != true && message['pending'] != true;
    final choice = await showModalBottomSheet<String>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Padding(
                padding: const EdgeInsets.fromLTRB(20, 4, 20, 12),
                child: Align(
                  alignment: Alignment.centerLeft,
                  child: Text(
                    'Message actions',
                    style: Theme.of(context).textTheme.titleMedium,
                  ),
                ),
              ),
              if (mutable)
                Padding(
                  padding: const EdgeInsets.symmetric(horizontal: 16),
                  child: Wrap(
                    spacing: 8,
                    children: [
                      for (final emoji in ['👍', '❤️', '😂', '🎉', '👀', '😢'])
                        IconButton(
                          tooltip: 'React $emoji',
                          onPressed: () =>
                              Navigator.pop(context, 'react:$emoji'),
                          icon: Text(
                            emoji,
                            style: const TextStyle(fontSize: 24),
                          ),
                        ),
                    ],
                  ),
                ),
              if (mutable) ...[
                _actionTile(context, 'Reply', Icons.reply, 'reply'),
                if (widget.threadId == null)
                  _actionTile(
                    context,
                    'Reply in thread',
                    Icons.forum_outlined,
                    'thread',
                  )
                else if (message['subthreadTargetId'] != null &&
                    message['subthreadTargetId'] != widget.threadId)
                  _actionTile(
                    context,
                    'Start subthread',
                    Icons.forum_outlined,
                    'subthread',
                  ),
              ],
              if (message['deleted'] != true &&
                  _str(message['body']).isNotEmpty)
                _actionTile(context, 'Copy text', Icons.copy_outlined, 'copy'),
              if (mutable && message['mine'] == true)
                _actionTile(context, 'Edit', Icons.edit_outlined, 'edit'),
              if (mutable && _data['canPin'] == true)
                _actionTile(
                  context,
                  (_data['pinnedIds'] as List? ?? []).contains(message['id'])
                      ? 'Unpin'
                      : 'Pin',
                  Icons.push_pin_outlined,
                  'pin',
                ),
              if (mutable && message['mine'] == true)
                _actionTile(
                  context,
                  'Remove message',
                  Icons.delete_outline,
                  'retract',
                ),
              if (mutable &&
                  message['mine'] != true &&
                  _data['canModerate'] == true)
                _actionTile(
                  context,
                  'Moderate message',
                  Icons.shield_outlined,
                  'moderate',
                ),
              if (message['failed'] == true && message['localId'] != null)
                _actionTile(context, 'Retry', Icons.refresh_rounded, 'retry'),
              if (message['safetyScores'] != null)
                _actionTile(
                  context,
                  'Safety scores',
                  Icons.shield_outlined,
                  'scores',
                ),
              const SizedBox(height: 12),
            ],
          ),
        ),
      ),
    );
    if (!mounted || choice == null) {
      return;
    }
    if (choice.startsWith('react:')) {
      await _command('conversation.reaction', {
        'targetId': message['id'],
        'emoji': choice.substring(6),
      });
      return;
    }
    switch (choice) {
      case 'scores':
        await _safetyScores(message['safetyScores']);
      case 'retry':
        await _command('conversation.retry', {'localId': message['localId']});
      case 'reply':
        _replyTo(message);
      case 'subthread':
        await _thread(message['subthreadTargetId'] as String);
      case 'thread':
        await _thread(
          _str(
            message['threadTargetId'],
            _str(message['threadId'], _str(message['id'])),
          ),
        );
      case 'copy':
        await Clipboard.setData(ClipboardData(text: _str(message['body'])));
      case 'edit':
        _restoredEditAttempt = 0;
        setState(() {
          _edit = message;
          _reply = null;
          _draft.text = _str(message['body']);
        });
        _draft.selection = TextSelection.collapsed(offset: _draft.text.length);
        _focus.requestFocus();
      case 'pin':
        await _command('conversation.pin', {
          'targetId': message['id'],
          'pinned': !(_data['pinnedIds'] as List? ?? []).contains(
            message['id'],
          ),
        });
      case 'retract':
      case 'moderate':
        if (await _confirm(
          'Remove this message?',
          'The message will be removed for everyone.',
        )) {
          await _command('conversation.$choice', {'targetId': message['id']});
        }
    }
  }

  Widget _actionTile(
    BuildContext context,
    String label,
    IconData icon,
    String value,
  ) => ListTile(
    leading: Icon(icon),
    title: Text(label),
    onTap: () => Navigator.pop(context, value),
  );

  Future<bool> _confirm(
    String title,
    String body, {
    String action = 'Remove',
  }) async =>
      await showDialog<bool>(
        context: context,
        builder: (context) => AlertDialog(
          title: Text(title),
          content: Text(body),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context, false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(context, true),
              child: Text(action),
            ),
          ],
        ),
      ) ??
      false;

  Future<void> _thread(String threadId) async {
    Navigator.of(context).restorablePushNamed(
      'conversation',
      arguments: {
        'jid': widget.jid,
        'title': widget.title,
        'group': widget.group,
        'threadId': threadId,
      },
    );
  }

  Future<void> _startCall(bool video) async {
    if (_startingCall) {
      return;
    }
    setState(() => _startingCall = true);
    await _command('call.start', {'video': video});
    if (!mounted) {
      return;
    }
    setState(() => _startingCall = false);
    if (_error == null && _active) {
      Navigator.of(context).restorablePushNamed('call');
    }
  }

  Future<void> _menu(String value) async {
    switch (value) {
      case 'audio':
        await _startCall(false);
      case 'video':
        await _startCall(true);
      case 'members':
        await _members();
      case 'threads':
        await _threads();
      case 'extensions':
        await Navigator.of(context).push(
          MaterialPageRoute<void>(
            builder: (_) => RoomExtensionsScreen(
              bridge: widget.bridge,
              room: widget.jid,
              showForm: _commandForm,
            ),
          ),
        );
      case 'planning':
        await Navigator.of(context).push(
          MaterialPageRoute<void>(
            builder: (_) =>
                TripPlanScreen(bridge: widget.bridge, room: widget.jid),
          ),
        );
      case 'pins':
        await _pins();
      case 'channelMedia':
        await _setMediaEnabled(
          'mediaDisabledConversations',
          widget.jid.split('/').first.trim().toLowerCase(),
          !_channelMediaOn,
        );
      case 'serverMedia':
        await _setMediaEnabled(
          'mediaDisabledServers',
          _mediaServer.canonical,
          !_serverMediaOn,
        );
      case 'notifications':
        await _notifications();
      case 'settings':
        await _roomSettings();
      case 'rename':
        await _renameGroup();
      case 'invite':
        await _inviteGroup();
      case 'inviteRoom':
        await _inviteToRoom();
      case 'blockPeer':
        await _toggleBlockPeer();
      case 'leaveHome':
        if (await _confirm(
          'Leave this room?',
          'You can rejoin later from Rooms you left.',
          action: 'Leave',
        )) {
          await _command('room.leaveHome', {'name': widget.title});
          if (mounted && _error == null) {
            Navigator.of(context).pop();
          }
        }
      case 'leave':
        if (await _confirm(
          'Leave this group?',
          'You will need an invitation to join again.',
          action: 'Leave',
        )) {
          await _command('group.leave');
          if (mounted && _error == null) {
            Navigator.of(context).pop();
          }
        }
      case 'leaveRoomCall':
        await _command('call.leaveRetained');
        await _refreshRoomCallState();
    }
  }

  Future<void> _joinWithPassword() async {
    final password = _passwordController.text;
    if (password.isEmpty || _joiningPassword) {
      return;
    }
    setState(() => _joiningPassword = true);
    try {
      await _command('conversation.joinWithPassword', {'password': password});
      if (mounted && _error == null) {
        _passwordController.clear();
      }
    } finally {
      if (mounted) {
        setState(() => _joiningPassword = false);
      }
    }
  }

  Future<void> _inviteToRoom({
    String? initialJid,
    String? initialReason,
  }) async {
    String jidValue = initialJid?.trim() ?? '';
    String reasonValue = initialReason?.trim() ?? '';
    if (jidValue.isEmpty) {
      final jidController = TextEditingController();
      final reasonController = TextEditingController();
      final formKey = GlobalKey<FormState>();
      final accepted =
          await showDialog<bool>(
            context: context,
            builder: (context) => _DialogControllers(
              controllers: [jidController, reasonController],
              builder: (context) => AlertDialog(
                title: const Text('Invite someone'),
                content: Form(
                  key: formKey,
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      TextFormField(
                        controller: jidController,
                        autofocus: true,
                        decoration: const InputDecoration(
                          labelText: 'User JID',
                          hintText: 'alice@example.com',
                        ),
                        validator: (value) {
                          final trimmed = value?.trim() ?? '';
                          if (trimmed.isEmpty || !trimmed.contains('@')) {
                            return 'Enter a valid JID.';
                          }
                          return null;
                        },
                      ),
                      const SizedBox(height: 12),
                      TextField(
                        controller: reasonController,
                        decoration: const InputDecoration(
                          labelText: 'Reason (optional)',
                        ),
                      ),
                    ],
                  ),
                ),
                actions: [
                  TextButton(
                    onPressed: () => Navigator.pop(context, false),
                    child: const Text('Cancel'),
                  ),
                  FilledButton(
                    onPressed: () {
                      if (formKey.currentState?.validate() == true) {
                        Navigator.pop(context, true);
                      }
                    },
                    child: const Text('Send invite'),
                  ),
                ],
              ),
            ),
          ) ??
          false;
      if (!accepted || !mounted) {
        return;
      }
      jidValue = jidController.text.trim();
      reasonValue = reasonController.text.trim();
    }
    await _command('room.invite', {
      'roomJid': widget.jid,
      'inviteeJid': jidValue,
      if (reasonValue.isNotEmpty) 'reason': reasonValue,
    });
    if (mounted && _error == null) {
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(SnackBar(content: Text('Invited $jidValue')));
    }
  }

  Future<void> _setRoomTopic(String topic) async {
    final config = await _command('room.config');
    if (!mounted || config is! Map) {
      return;
    }
    await _command('room.save', {
      'name': _str(config['name'], widget.title),
      'description': topic,
      'forum': config['forum'] == true,
      'pinPermission': _str(config['pinPermission'], 'admins_only'),
    });
  }

  Future<void> _promptRoomTopic() async {
    final config = await _command('room.config');
    if (!mounted || config is! Map) {
      return;
    }
    final controller = TextEditingController(text: _str(config['description']));
    final save =
        await showDialog<bool>(
          context: context,
          builder: (context) => _DialogControllers(
            controllers: [controller],
            builder: (context) => AlertDialog(
              title: const Text('Set room topic'),
              content: TextField(
                controller: controller,
                autofocus: true,
                maxLines: 3,
                decoration: const InputDecoration(labelText: 'Topic'),
              ),
              actions: [
                TextButton(
                  onPressed: () => Navigator.pop(context, false),
                  child: const Text('Cancel'),
                ),
                FilledButton(
                  onPressed: () => Navigator.pop(context, true),
                  child: const Text('Save'),
                ),
              ],
            ),
          ),
        ) ??
        false;
    if (save && mounted) {
      await _command('room.save', {
        'name': _str(config['name'], widget.title),
        'description': controller.text.trim(),
        'forum': config['forum'] == true,
        'pinPermission': _str(config['pinPermission'], 'admins_only'),
      });
    }
  }

  Future<void> _toggleBlockPeer() async {
    final blocked = (widget.bridge.home['blockedJids'] as List? ?? const [])
        .contains(widget.jid);
    if (blocked) {
      await _command('blocking.unblock', {'jid': widget.jid});
      return;
    }
    if (await _confirm(
      'Block ${widget.title}?',
      'Blocked users cannot message you or see your presence.',
      action: 'Block',
    )) {
      await _command('blocking.block', {'jid': widget.jid});
    }
  }

  Future<void> _notifications() async {
    final current = _str(_data['notifyMode'], 'always').toLowerCase();
    final value = await showModalBottomSheet<String>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Padding(
              padding: const EdgeInsets.all(16),
              child: Text(
                'Notifications',
                style: Theme.of(context).textTheme.titleLarge,
              ),
            ),
            for (final entry in {
              'always': 'All messages',
              'on_mention': 'Mentions only',
              'never': 'Muted',
            }.entries)
              ListTile(
                leading: Icon(
                  current == entry.key
                      ? Icons.radio_button_checked
                      : Icons.radio_button_unchecked,
                ),
                title: Text(entry.value),
                onTap: () => Navigator.pop(context, entry.key),
              ),
            const SizedBox(height: 12),
          ],
        ),
      ),
    );
    if (value != null) {
      await _command('conversation.notify', {'mode': value});
    }
  }

  Future<void> _threads() async {
    final threads = _maps(_data['threads']);
    final id = await showModalBottomSheet<String>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: SizedBox(
          height: MediaQuery.sizeOf(context).height * .65,
          child: Column(
            children: [
              Padding(
                padding: const EdgeInsets.all(16),
                child: Text(
                  'Threads',
                  style: Theme.of(context).textTheme.titleLarge,
                ),
              ),
              Expanded(
                child: threads.isEmpty
                    ? const Center(child: Text('No threads in loaded history'))
                    : ListView(
                        children: [
                          for (final thread in threads)
                            ListTile(
                              leading: const Icon(Icons.forum_outlined),
                              title: Text(
                                _str(thread['body']),
                                maxLines: 2,
                                overflow: TextOverflow.ellipsis,
                              ),
                              subtitle: Text(
                                '${thread['replyCount'] ?? 0} replies · ${_str(thread['author'])}',
                              ),
                              onTap: () => Navigator.pop(
                                context,
                                _str(thread['threadId']),
                              ),
                            ),
                        ],
                      ),
              ),
            ],
          ),
        ),
      ),
    );
    if (id != null && mounted) {
      await _thread(id);
    }
  }

  Future<void> _pins() async {
    final ids = _data['pinnedIds'] as List? ?? [];
    final messages = _maps(
      _data['messages'],
    ).where((message) => ids.contains(message['id'])).toList();
    if (!mounted) {
      return;
    }
    await showModalBottomSheet<void>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: SizedBox(
          height: MediaQuery.sizeOf(context).height * .65,
          child: Column(
            children: [
              Padding(
                padding: const EdgeInsets.all(16),
                child: Text(
                  'Pinned messages',
                  style: Theme.of(context).textTheme.titleLarge,
                ),
              ),
              Expanded(
                child: messages.isEmpty
                    ? const Center(
                        child: Text('No pinned messages in loaded history'),
                      )
                    : ListView(
                        children: [
                          for (final message in messages)
                            ListTile(
                              leading: const Icon(Icons.push_pin_outlined),
                              title: Text(_str(message['body'])),
                              subtitle: Text(_str(message['author'])),
                            ),
                        ],
                      ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Future<void> _search() async {
    if (_searchOpen) return;
    _searchOpen = true;
    try {
      await showModalBottomSheet<void>(
        context: context,
        isScrollControlled: true,
        showDragHandle: true,
        builder: (context) => _SearchSheet(
          title: 'Search messages',
          search: (value) async =>
              _maps(await _command('conversation.search', {'query': value})),
          tile: (context, result) => ListTile(
            title: Text(_str(result['body'])),
            subtitle: Text(_str(result['author'], _str(result['from']))),
          ),
        ),
      );
    } finally {
      _searchOpen = false;
    }
  }

  Future<void> _members() async {
    final result = await _command('conversation.members');
    if (!mounted) {
      return;
    }
    final members = result is Map ? _maps(result['members']) : _maps(result);
    await showModalBottomSheet<void>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: SizedBox(
          height: MediaQuery.sizeOf(context).height * .7,
          child: Column(
            children: [
              Padding(
                padding: const EdgeInsets.all(16),
                child: Text(
                  'Members',
                  style: Theme.of(context).textTheme.titleLarge,
                ),
              ),
              Expanded(
                child: members.isEmpty
                    ? const Center(child: Text('No members available'))
                    : ListView(
                        children: [
                          for (final member in members)
                            ListTile(
                              leading: const CircleAvatar(
                                child: Icon(Icons.person_outline),
                              ),
                              title: Text(
                                _str(member['name'], _str(member['jid'])),
                              ),
                              subtitle: Text(
                                _str(
                                  member['affiliation'],
                                  _str(member['role']),
                                ),
                              ),
                              onTap: () => _profile({
                                'authorJid': member['jid'],
                                'author': member['name'],
                              }),
                              trailing: _data['canManageMembers'] == true
                                  ? PopupMenuButton<String>(
                                      onSelected: (action) async {
                                        if (action == 'kick') {
                                          await _command('room.kick', {
                                            'nick':
                                                member['nick'] ??
                                                member['name'],
                                          });
                                        } else {
                                          await _command('room.affiliation', {
                                            'targetJid': member['jid'],
                                            'affiliation': action,
                                          });
                                        }
                                      },
                                      itemBuilder: (context) => const [
                                        PopupMenuItem(
                                          value: 'member',
                                          child: Text('Make member'),
                                        ),
                                        PopupMenuItem(
                                          value: 'admin',
                                          child: Text('Make admin'),
                                        ),
                                        PopupMenuItem(
                                          value: 'kick',
                                          child: Text('Remove from room'),
                                        ),
                                        PopupMenuItem(
                                          value: 'outcast',
                                          child: Text('Ban'),
                                        ),
                                      ],
                                    )
                                  : null,
                            ),
                        ],
                      ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Future<void> _roomSettings() async {
    final result = await _command('room.config');
    if (!mounted || result is! Map) {
      return;
    }
    final name = TextEditingController(
      text: _str(result['name'], widget.title),
    );
    final description = TextEditingController(
      text: _str(result['description']),
    );
    var forum = result['forum'] == true;
    var pinPermission = _str(result['pinPermission'], 'admins_only');
    if (!['admins_only', 'anyone'].contains(pinPermission)) {
      pinPermission = 'admins_only';
    }
    final save = await showDialog<String>(
      context: context,
      builder: (context) => _DialogControllers(
        controllers: [name, description],
        builder: (context) => StatefulBuilder(
          builder: (context, update) => AlertDialog(
            title: const Text('Room settings'),
            content: SingleChildScrollView(
              child: Column(
                mainAxisSize: MainAxisSize.min,
                children: [
                  TextField(
                    controller: name,
                    decoration: const InputDecoration(labelText: 'Name'),
                  ),
                  const SizedBox(height: 16),
                  TextField(
                    controller: description,
                    maxLines: 3,
                    decoration: const InputDecoration(labelText: 'Description'),
                  ),
                  const SizedBox(height: 16),
                  SwitchListTile(
                    contentPadding: EdgeInsets.zero,
                    title: const Text('Forum room'),
                    subtitle: const Text(
                      'Organize the conversation around threads',
                    ),
                    value: forum,
                    onChanged: (value) => update(() => forum = value),
                  ),
                  DropdownButtonFormField<String>(
                    initialValue: pinPermission,
                    isExpanded: true,
                    decoration: const InputDecoration(
                      labelText: 'Who can pin messages',
                    ),
                    items: [
                      for (final permission in ['admins_only', 'anyone'])
                        DropdownMenuItem(
                          value: permission,
                          child: Text(
                            permission == 'admins_only'
                                ? 'Owners and admins'
                                : 'Everyone',
                            overflow: TextOverflow.ellipsis,
                          ),
                        ),
                    ],
                    onChanged: (value) =>
                        update(() => pinPermission = value ?? pinPermission),
                  ),
                  const SizedBox(height: 16),
                  TextButton.icon(
                    onPressed: () => Navigator.pop(context, 'destroy'),
                    icon: const Icon(Icons.delete_forever_outlined),
                    label: const Text('Delete room'),
                  ),
                ],
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(context),
                child: const Text('Cancel'),
              ),
              FilledButton(
                onPressed: () => Navigator.pop(context, 'save'),
                child: const Text('Save'),
              ),
            ],
          ),
        ),
      ),
    );
    if (save == 'save') {
      await _command('room.save', {
        'name': name.text.trim(),
        'description': description.text.trim(),
        'forum': forum,
        'pinPermission': pinPermission,
      });
    }
    if (save == 'destroy' &&
        mounted &&
        await _confirm(
          'Delete this room?',
          'Everyone will lose access to the room.',
          action: 'Delete',
        )) {
      await _command('room.destroy');
      if (mounted && _error == null) {
        Navigator.of(context).pop();
      }
    }
  }

  Future<void> _renameGroup() async {
    final name = TextEditingController(text: widget.title);
    final rename = await showDialog<bool>(
      context: context,
      builder: (context) => _DialogControllers(
        controllers: [name],
        builder: (context) => AlertDialog(
          title: const Text('Rename group'),
          content: TextField(
            controller: name,
            maxLength: 100,
            decoration: const InputDecoration(labelText: 'Group name'),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context, false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(context, true),
              child: const Text('Save'),
            ),
          ],
        ),
      ),
    );
    if (rename == true) {
      await _command('group.rename', {'name': name.text.trim()});
    }
  }

  Future<void> _inviteGroup() async {
    await showModalBottomSheet<void>(
      context: context,
      isScrollControlled: true,
      showDragHandle: true,
      builder: (sheetContext) => _SearchSheet(
        title: 'Find someone to invite',
        search: (value) async =>
            _maps(await _command('directory.search', {'query': value})),
        tile: (context, person) => ListTile(
          leading: const Icon(Icons.person_add_outlined),
          title: Text(_str(person['name'], _str(person['jid']))),
          subtitle: Text(_str(person['jid'])),
          onTap: () async {
            var fullHistory = false;
            final invite = await showDialog<bool>(
              context: context,
              builder: (context) => StatefulBuilder(
                builder: (context, update) => AlertDialog(
                  title: Text(
                    'Invite ${_str(person['name'], _str(person['jid']))}?',
                  ),
                  content: SwitchListTile(
                    contentPadding: EdgeInsets.zero,
                    title: const Text('Share full history'),
                    subtitle: const Text(
                      'Otherwise they will see messages from the moment they join.',
                    ),
                    value: fullHistory,
                    onChanged: (value) => update(() => fullHistory = value),
                  ),
                  actions: [
                    TextButton(
                      onPressed: () => Navigator.pop(context, false),
                      child: const Text('Cancel'),
                    ),
                    FilledButton(
                      onPressed: () => Navigator.pop(context, true),
                      child: const Text('Invite'),
                    ),
                  ],
                ),
              ),
            );
            if (invite == true) {
              if (sheetContext.mounted) {
                Navigator.pop(sheetContext);
              }
              await _command('group.invite', {
                'inviteeJid': person['jid'],
                'fullHistory': fullHistory,
              });
            }
          },
        ),
      ),
    );
  }

  Future<void> _profile(Map<String, dynamic> message) async {
    final jid = _str(message['authorJid']);
    if (jid.isEmpty) {
      return;
    }
    final result = await _command('profile.load', {'jid': jid});
    if (!mounted) {
      return;
    }
    final profile = result is Map ? result : <String, dynamic>{};
    final messagePerson =
        await showModalBottomSheet<bool>(
          context: context,
          showDragHandle: true,
          builder: (context) => SafeArea(
            child: SingleChildScrollView(
              child: Padding(
                padding: const EdgeInsets.all(24),
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    CircleAvatar(
                      radius: 36,
                      backgroundImage: profile['avatar'] is Uint8List
                          ? MemoryImage(profile['avatar'] as Uint8List)
                          : null,
                      child: profile['avatar'] is Uint8List
                          ? null
                          : const Icon(Icons.person_outline, size: 36),
                    ),
                    const SizedBox(height: 16),
                    Text(
                      _str(
                        profile['fullName'],
                        _str(profile['nickname'], _str(message['author'], jid)),
                      ),
                      style: Theme.of(context).textTheme.headlineSmall,
                    ),
                    Text(jid),
                    if (profile['note'] != null)
                      Padding(
                        padding: const EdgeInsets.only(top: 12),
                        child: Text(_str(profile['note'])),
                      ),
                    if (profile['mood'] != null)
                      Padding(
                        padding: const EdgeInsets.only(top: 8),
                        child: Text(_str(profile['mood'])),
                      ),
                    const SizedBox(height: 24),
                    FilledButton.icon(
                      onPressed: () => Navigator.pop(context, true),
                      icon: const Icon(Icons.chat_bubble_outline),
                      label: const Text('Message'),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ) ??
        false;
    if (!messagePerson || !mounted || jid == widget.jid) {
      return;
    }
    Navigator.of(context).restorablePushNamed(
      'conversation',
      arguments: {
        'jid': jid,
        'title': _str(message['author'], jid),
        'group': false,
      },
    );
  }

  Future<void> _gifPicker() async {
    await showModalBottomSheet<void>(
      context: context,
      isScrollControlled: true,
      showDragHandle: true,
      builder: (context) => GifPickerSheet(
        search: (value) async => _maps(
          await widget.bridge.invokeQuiet('gif.search', {'query': value}),
        ),
        onSelect: (url) {
          Navigator.pop(context);
          unawaited(_sendImmediate('conversation.gif', {'url': url}));
        },
      ),
    );
  }

  Future<void> _stickerPicker() async {
    final result = await _command('stickers.load');
    if (!mounted) {
      return;
    }
    final packs = _maps(result);
    await showModalBottomSheet<void>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: SizedBox(
          height: MediaQuery.sizeOf(context).height * .65,
          child: ListView(
            children: [
              Padding(
                padding: const EdgeInsets.all(16),
                child: Row(
                  children: [
                    Expanded(
                      child: Text(
                        'Stickers',
                        style: Theme.of(context).textTheme.titleLarge,
                      ),
                    ),
                    FilledButton.tonalIcon(
                      onPressed: () {
                        Navigator.pop(context);
                        unawaited(_createStickerPack());
                      },
                      icon: const Icon(Icons.add),
                      label: const Text('Create'),
                    ),
                  ],
                ),
              ),
              if (packs.isEmpty)
                const Padding(
                  padding: EdgeInsets.all(32),
                  child: Text('No sticker packs yet.'),
                ),
              for (final pack in packs) ...[
                ListTile(
                  title: Text(_str(pack['name'])),
                  trailing: IconButton(
                    tooltip: 'Remove sticker pack',
                    icon: const Icon(Icons.delete_outline),
                    onPressed: () async {
                      Navigator.pop(context);
                      if (await _confirm(
                        'Remove this sticker pack?',
                        'The pack will be removed from your collection.',
                      )) {
                        await _command('stickers.remove', {
                          'packId': pack['id'],
                        });
                      }
                    },
                  ),
                ),
                Padding(
                  padding: const EdgeInsets.symmetric(horizontal: 16),
                  child: Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: [
                      for (final item in _maps(pack['stickers']))
                        Tooltip(
                          message: _str(item['desc']),
                          child: InkWell(
                            borderRadius: BorderRadius.circular(12),
                            onTap: () async {
                              Navigator.pop(context);
                              await _sendImmediate('conversation.sticker', {
                                'packId': pack['id'],
                                'index': item['index'],
                              });
                            },
                            child: SizedBox(
                              width: 80,
                              height: 80,
                              child: !isSafeHttpsUrl(_str(item['url']))
                                  ? const Icon(Icons.emoji_emotions_outlined)
                                  : Image.network(
                                      _str(item['url']).trim(),
                                      semanticLabel: _str(item['desc']),
                                      errorBuilder: (_, error, stack) =>
                                          const Icon(
                                            Icons.broken_image_outlined,
                                          ),
                                    ),
                            ),
                          ),
                        ),
                    ],
                  ),
                ),
              ],
              const SizedBox(height: 24),
            ],
          ),
        ),
      ),
    );
  }

  Future<void> _createStickerPack() async {
    final name = TextEditingController();
    final summary = TextEditingController();
    final formKey = GlobalKey<FormState>();
    final create = await showDialog<bool>(
      context: context,
      builder: (context) => _DialogControllers(
        controllers: [name, summary],
        builder: (context) => AlertDialog(
          scrollable: true,
          title: const Text('Create sticker pack'),
          content: Form(
            key: formKey,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                TextFormField(
                  controller: name,
                  decoration: const InputDecoration(labelText: 'Pack name'),
                  validator: (value) => value == null || value.trim().isEmpty
                      ? 'Enter a name'
                      : null,
                ),
                const SizedBox(height: 16),
                TextField(
                  controller: summary,
                  decoration: const InputDecoration(labelText: 'Description'),
                ),
                const SizedBox(height: 16),
                const Text(
                  'Choose the images for your pack on the next screen.',
                ),
              ],
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context, false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: () {
                if (formKey.currentState?.validate() == true) {
                  Navigator.pop(context, true);
                }
              },
              child: const Text('Choose images'),
            ),
          ],
        ),
      ),
    );
    if (create == true) {
      await _command('stickers.create', {
        'name': name.text.trim(),
        'summary': summary.text.trim(),
      });
    }
  }

  Future<void> _slashCommands() async {
    final result = await _command('slash.list');
    if (!mounted) {
      return;
    }
    final commands = _maps(result);
    final command = await showModalBottomSheet<Map<String, dynamic>>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: SizedBox(
          height: MediaQuery.sizeOf(context).height * .6,
          child: Column(
            children: [
              Padding(
                padding: const EdgeInsets.all(16),
                child: Text(
                  'Commands',
                  style: Theme.of(context).textTheme.titleLarge,
                ),
              ),
              Expanded(
                child: commands.isEmpty
                    ? const Center(child: Text('No commands available'))
                    : ListView(
                        children: [
                          for (final command in commands)
                            ListTile(
                              leading: const Icon(Icons.terminal),
                              title: Text(
                                _str(command['name'], _str(command['node'])),
                              ),
                              subtitle: command['description'] == null
                                  ? null
                                  : Text(_str(command['description'])),
                              onTap: () => Navigator.pop(context, command),
                            ),
                        ],
                      ),
              ),
            ],
          ),
        ),
      ),
    );
    if (command == null) {
      return;
    }
    final response = await _command('slash.invoke', {
      'serviceJid': command['serviceJid'],
      'node': command['node'],
    });
    if (!mounted || response == null) {
      return;
    }
    await _commandForm(response, command);
  }

  Future<void> _commandForm(
    dynamic response,
    Map<String, dynamic> command,
  ) async {
    if (response is! Map) {
      return;
    }
    final form = response['form'] is Map
        ? Map<String, dynamic>.from(response['form'] as Map)
        : <String, dynamic>{};
    final fields = _maps(form['fields']);
    final notes = _maps(
      response['notes'],
    ).map((note) => _str(note['value'])).join('\n');
    if (fields.isEmpty && response['status'] != 'executing') {
      await _showDetails(
        _str(form['title'], 'Command result'),
        notes.isEmpty ? _str(response['status'], 'Completed') : notes,
      );
      return;
    }
    final controllers = <String, TextEditingController>{
      for (final field in fields)
        _str(field['name']): TextEditingController(
          text: (field['values'] as List? ?? []).join('\n'),
        ),
    };
    final formKey = GlobalKey<FormState>();
    final actions = (response['actions'] as List? ?? const ['complete'])
        .map((action) => action.toString())
        .toList();
    final action = await showDialog<String>(
      context: context,
      useRootNavigator: false,
      builder: (context) => _DialogControllers(
        controllers: controllers.values.toList(),
        builder: (context) => StatefulBuilder(
          builder: (context, update) => AlertDialog(
            title: Text(_str(form['title'], 'Command')),
            content: Form(
              key: formKey,
              child: SingleChildScrollView(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    if (_str(form['instructions']).isNotEmpty)
                      Padding(
                        padding: const EdgeInsets.only(bottom: 16),
                        child: Text(_str(form['instructions'])),
                      ),
                    if (notes.isNotEmpty)
                      Padding(
                        padding: const EdgeInsets.only(bottom: 16),
                        child: Text(notes),
                      ),
                    for (final field in fields)
                      if (field['type'] != 'hidden')
                        Padding(
                          padding: const EdgeInsets.only(bottom: 16),
                          child: Builder(
                            builder: (context) {
                              final type = _str(field['type']);
                              final name = _str(field['name']);
                              final controller = controllers[name]!;
                              final label = _str(field['label'], name);
                              final options = _maps(field['options']);
                              if (type == 'fixed') {
                                return Text(controller.text);
                              }
                              if (type == 'boolean') {
                                return SwitchListTile(
                                  contentPadding: EdgeInsets.zero,
                                  title: Text(label),
                                  value:
                                      controller.text == '1' ||
                                      controller.text == 'true',
                                  onChanged: (value) => update(
                                    () => controller.text = value ? '1' : '0',
                                  ),
                                );
                              }
                              if (type == 'list_single' && options.isNotEmpty) {
                                return DropdownButtonFormField<String>(
                                  initialValue:
                                      options.any(
                                        (option) =>
                                            option['value'] == controller.text,
                                      )
                                      ? controller.text
                                      : null,
                                  decoration: InputDecoration(labelText: label),
                                  isExpanded: true,
                                  items: [
                                    for (final option in options)
                                      DropdownMenuItem(
                                        value: _str(option['value']),
                                        child: Text(
                                          _str(
                                            option['label'],
                                            _str(option['value']),
                                          ),
                                        ),
                                      ),
                                  ],
                                  onChanged: (value) =>
                                      controller.text = value ?? '',
                                  validator: (value) =>
                                      field['required'] == true &&
                                          (value == null || value.isEmpty)
                                      ? 'Choose a value'
                                      : null,
                                );
                              }
                              if (type == 'list_multi' && options.isNotEmpty) {
                                return Column(
                                  crossAxisAlignment: CrossAxisAlignment.start,
                                  children: [
                                    Text(
                                      label,
                                      style: Theme.of(
                                        context,
                                      ).textTheme.labelLarge,
                                    ),
                                    for (final option in options)
                                      CheckboxListTile(
                                        contentPadding: EdgeInsets.zero,
                                        title: Text(
                                          _str(
                                            option['label'],
                                            _str(option['value']),
                                          ),
                                        ),
                                        value: controller.text
                                            .split('\n')
                                            .contains(option['value']),
                                        onChanged: (checked) => update(() {
                                          final values = controller.text
                                              .split('\n')
                                              .where(
                                                (value) => value.isNotEmpty,
                                              )
                                              .toSet();
                                          if (checked == true) {
                                            values.add(_str(option['value']));
                                          } else {
                                            values.remove(option['value']);
                                          }
                                          controller.text = values.join('\n');
                                        }),
                                      ),
                                  ],
                                );
                              }
                              return TextFormField(
                                controller: controller,
                                maxLines:
                                    type == 'text_multi' || type == 'jid_multi'
                                    ? 4
                                    : 1,
                                obscureText: type == 'text_private',
                                decoration: InputDecoration(
                                  labelText: label,
                                  helperText: field['required'] == true
                                      ? 'Required'
                                      : null,
                                ),
                                validator: (value) =>
                                    field['required'] == true &&
                                        (value == null || value.trim().isEmpty)
                                    ? 'Enter a value'
                                    : null,
                              );
                            },
                          ),
                        ),
                  ],
                ),
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(context, 'cancel'),
                child: const Text('Cancel'),
              ),
              if (actions.contains('prev'))
                TextButton(
                  onPressed: () => Navigator.pop(context, 'prev'),
                  child: const Text('Previous'),
                ),
              for (final action in actions.where(
                (action) => action == 'next' || action == 'complete',
              ))
                FilledButton(
                  onPressed: () {
                    if (formKey.currentState?.validate() == true) {
                      Navigator.pop(context, action);
                    }
                  },
                  child: Text(action == 'next' ? 'Next' : 'Submit'),
                ),
            ],
          ),
        ),
      ),
    );
    final next = await _command('slash.submit', {
      'serviceJid': command['serviceJid'],
      'node': command['node'],
      'sessionId': response['sessionId'],
      'action': action ?? 'cancel',
      'fields': [
        for (final field in fields)
          {
            'name': field['name'],
            'values': controllers[_str(field['name'])]!.text.split('\n'),
          },
      ],
    });
    if (mounted && action != null && action != 'cancel' && next != null) {
      await _commandForm(next, command);
    }
  }

  Future<void> _showDetails(String title, dynamic details) => showDialog<void>(
    context: context,
    builder: (context) => AlertDialog(
      title: Text(title),
      content: SingleChildScrollView(
        child: SelectableText(
          details is Map
              ? details.entries
                    .map((entry) => '${entry.key}: ${entry.value}')
                    .join('\n')
              : details.toString(),
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('Close'),
        ),
      ],
    ),
  );
}

/// Owns temporary form controllers until the dialog's exit transition finishes.
/// Navigator.pop completes the caller's future before the route is unmounted.
class _DialogControllers extends StatefulWidget {
  const _DialogControllers({required this.controllers, required this.builder});
  final List<TextEditingController> controllers;
  final WidgetBuilder builder;

  @override
  State<_DialogControllers> createState() => _DialogControllersState();
}

class _DialogControllersState extends State<_DialogControllers> {
  @override
  void dispose() {
    for (final controller in widget.controllers) {
      controller.dispose();
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => widget.builder(context);
}

/// Shared search presentation stays on the existing XMPP history/directory
/// paths; it deliberately does not create an HTTP search client.
class _SearchSheet extends StatefulWidget {
  const _SearchSheet({
    required this.title,
    required this.search,
    required this.tile,
  });
  final String title;
  final Future<List<Map<String, dynamic>>> Function(String query) search;
  final Widget Function(BuildContext context, Map<String, dynamic> result) tile;
  @override
  State<_SearchSheet> createState() => _SearchSheetState();
}

class _SearchSheetState extends State<_SearchSheet> {
  final _controller = TextEditingController();
  List<Map<String, dynamic>> _results = [];
  bool _loading = false;
  bool _searched = false;
  int _generation = 0;
  String? _failure;

  Future<void> _search(String value) async {
    if (value.trim().isEmpty) {
      return;
    }
    final generation = ++_generation;
    setState(() {
      _loading = true;
      _failure = null;
    });
    try {
      final results = await widget.search(value.trim());
      if (mounted && generation == _generation) {
        setState(() {
          _results = results;
          _searched = true;
        });
      }
    } catch (error) {
      if (mounted && generation == _generation) {
        setState(() => _failure = error.toString());
      }
    } finally {
      if (mounted && generation == _generation) {
        setState(() => _loading = false);
      }
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => Padding(
    padding: EdgeInsets.only(bottom: MediaQuery.viewInsetsOf(context).bottom),
    child: SafeArea(
      child: SizedBox(
        height:
            (MediaQuery.sizeOf(context).height -
                    MediaQuery.viewInsetsOf(context).bottom)
                .clamp(0.0, double.infinity)
                .toDouble() *
            .7,
        child: Column(
          children: [
            Padding(
              padding: const EdgeInsets.fromLTRB(20, 8, 20, 16),
              child: SearchBar(
                controller: _controller,
                hintText: widget.title,
                autoFocus: true,
                leading: const Icon(Icons.search),
                trailing: [
                  IconButton(
                    tooltip: 'Search',
                    onPressed: () => _search(_controller.text),
                    icon: const Icon(Icons.arrow_forward),
                  ),
                ],
                onSubmitted: _search,
              ),
            ),
            if (_loading) const LinearProgressIndicator(),
            if (_failure != null)
              Padding(
                padding: const EdgeInsets.all(16),
                child: Text(_failure!),
              ),
            Expanded(
              child: _results.isEmpty
                  ? Center(
                      child: Text(
                        _loading
                            ? 'Searching…'
                            : _searched
                            ? 'No results found'
                            : 'Enter a search term',
                      ),
                    )
                  : ListView.builder(
                      itemCount: _results.length,
                      itemBuilder: (context, index) =>
                          widget.tile(context, _results[index]),
                    ),
            ),
          ],
        ),
      ),
    ),
  );
}

String _str(dynamic value, [String fallback = '']) =>
    value == null ? fallback : value.toString();

List<Map<String, dynamic>> _maps(dynamic value) => value is List
    ? value
          .whereType<Map>()
          .map((item) => Map<String, dynamic>.from(item))
          .toList()
    : const [];

DateTime? _date(Map<String, dynamic> message) {
  final timestamp = message['timestamp'];
  if (timestamp is num) {
    return DateTime.fromMillisecondsSinceEpoch(timestamp.toInt());
  }
  return DateTime.tryParse(_str(timestamp))?.toLocal();
}
