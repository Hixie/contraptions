APP = WebWindow.app
BINARY = webwindow
BUNDLE_ID = local.webwindow
APP_DIR = $(HOME)/Applications
BIN_DIR = $(HOME)/.local/bin

LIBRARY = url.swift state.swift dialog.swift browser.swift menu.swift
ICON_SOURCE = icon.swift
SOURCES = main.swift $(LIBRARY)
TEST_SOURCES = $(LIBRARY) $(ICON_SOURCE) tests/main.swift
# Application bundle metadata copied to WebWindow.app/Contents/Info.plist and
# embedded into the executable's __info_plist section.
INFO_PLIST = app-info.plist

$(APP): $(SOURCES) $(ICON_SOURCE) $(INFO_PLIST)
	rm -rf $(APP).new
	mkdir -p $(APP).new/Contents/MacOS $(APP).new/Contents/Resources
	cp $(INFO_PLIST) $(APP).new/Contents/Info.plist
	printf 'APPL????' > $(APP).new/Contents/PkgInfo
	printf 'import Foundation\ntry writeAppIconset(to: URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true))\n' > $(APP).new/main.swift
	swiftc -O -o $(APP).new/make-icon $(ICON_SOURCE) $(APP).new/main.swift
	./$(APP).new/make-icon $(APP).new/AppIcon.iconset
	iconutil -c icns -o $(APP).new/Contents/Resources/AppIcon.icns $(APP).new/AppIcon.iconset
	rm -rf $(APP).new/main.swift $(APP).new/make-icon $(APP).new/AppIcon.iconset
	swiftc -O -Xlinker -sectcreate -Xlinker __TEXT \
	  -Xlinker __info_plist -Xlinker $(INFO_PLIST) \
	  -o $(APP).new/Contents/MacOS/$(BINARY) $(SOURCES)
	codesign --force --deep --sign - --identifier $(BUNDLE_ID) $(APP).new
	rm -rf $(APP)
	mv $(APP).new $(APP)

run: $(APP)
	./$(APP)/Contents/MacOS/$(BINARY)

test: $(APP) $(TEST_SOURCES) $(INFO_PLIST)
	swiftc -Xlinker -sectcreate -Xlinker __TEXT \
	  -Xlinker __info_plist -Xlinker $(INFO_PLIST) \
	  -o $(BINARY)-tests $(TEST_SOURCES)
	./$(BINARY)-tests

install: $(APP)
	mkdir -p "$(APP_DIR)" "$(BIN_DIR)"
	rm -rf "$(APP_DIR)/$(APP).new"
	cp -R $(APP) "$(APP_DIR)/$(APP).new"
	codesign --force --deep --sign - --identifier $(BUNDLE_ID) "$(APP_DIR)/$(APP).new"
	rm -rf "$(APP_DIR)/$(APP)"
	mv "$(APP_DIR)/$(APP).new" "$(APP_DIR)/$(APP)"
	ln -sfn "$(APP_DIR)/$(APP)/Contents/MacOS/$(BINARY)" "$(BIN_DIR)/$(BINARY)"

uninstall:
	rm -rf "$(APP_DIR)/$(APP)"
	rm -f "$(BIN_DIR)/$(BINARY)"

clean:
	rm -rf $(APP) $(APP).new $(BINARY)-tests

.PHONY: run test install uninstall clean
