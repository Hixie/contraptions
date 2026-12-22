APP = ReviewWorktree.app
BINARY = review-worktree
BUNDLE_ID = local.review-worktree
APP_DIR = $(HOME)/Applications
BIN_DIR = $(HOME)/.local/bin
LSREGISTER = /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

LIBRARY = review.swift
SOURCES = main.swift $(LIBRARY)
TEST_SOURCES = $(LIBRARY) tests/main.swift
INFO_PLIST = app-info.plist

$(BINARY): $(SOURCES)
	swiftc -O -o $(BINARY) $(SOURCES)

test: $(BINARY) $(TEST_SOURCES)
	swiftc -o $(BINARY)-tests $(TEST_SOURCES)
	./$(BINARY)-tests

install: $(BINARY) $(INFO_PLIST)
	mkdir -p "$(APP_DIR)" "$(BIN_DIR)"
	rm -rf "$(APP_DIR)/$(APP).new"
	mkdir -p "$(APP_DIR)/$(APP).new/Contents/MacOS"
	cp $(INFO_PLIST) "$(APP_DIR)/$(APP).new/Contents/Info.plist"
	cp $(BINARY) "$(APP_DIR)/$(APP).new/Contents/MacOS/$(BINARY)"
	codesign --force --sign - --identifier $(BUNDLE_ID) "$(APP_DIR)/$(APP).new"
	rm -rf "$(APP_DIR)/$(APP)"
	mv "$(APP_DIR)/$(APP).new" "$(APP_DIR)/$(APP)"
	$(LSREGISTER) -f "$(APP_DIR)/$(APP)"
	ln -sfn "$(APP_DIR)/$(APP)/Contents/MacOS/$(BINARY)" "$(BIN_DIR)/$(BINARY)"

uninstall:
	-$(LSREGISTER) -u "$(APP_DIR)/$(APP)"
	rm -rf "$(APP_DIR)/$(APP)"
	rm -f "$(BIN_DIR)/$(BINARY)"

clean:
	rm -rf $(BINARY) $(BINARY)-tests

.PHONY: test install uninstall clean
