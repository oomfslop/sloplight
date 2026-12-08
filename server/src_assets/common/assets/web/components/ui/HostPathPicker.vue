<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref } from 'vue';
import { useI18n } from 'vue-i18n';

import { apiGet } from '@/services/client';
import AppButton from './AppButton.vue';
import UiIcon from './UiIcon.vue';

interface BrowseEntry {
  name: string;
  path: string;
  type: 'directory' | 'file';
}

const props = withDefaults(
  defineProps<{
    title: string;
    type: 'directory' | 'executable' | 'file';
    initialPath?: string;
    pickDirectory?: boolean;
  }>(),
  {
    initialPath: '',
    pickDirectory: undefined,
  },
);

const emit = defineEmits<{
  pick: [path: string];
  close: [];
}>();

const { t } = useI18n();

const dialog = ref<HTMLDialogElement | null>(null);
const currentPath = ref('');
const parentPath = ref('');
const pathInput = ref('');
const selection = ref('');
const entries = ref<BrowseEntry[]>([]);
const loading = ref(false);
const failed = ref(false);
const directoriesPickable = computed(() => props.pickDirectory ?? props.type === 'directory');
let returnFocus: HTMLElement | null = null;
let requestId = 0;

function parseEntries(value: unknown): BrowseEntry[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (entry): entry is BrowseEntry =>
      typeof entry?.name === 'string' &&
      typeof entry.path === 'string' &&
      (entry.type === 'directory' || entry.type === 'file'),
  );
}

async function load(path: string): Promise<void> {
  const id = ++requestId;
  loading.value = true;
  failed.value = false;
  try {
    const query = new URLSearchParams({ type: props.type });
    if (path.trim()) query.set('path', path.trim());
    const response = await apiGet<{ path?: unknown; parent?: unknown; entries?: unknown }>(
      `/api/browse?${query.toString()}`,
    );
    if (id !== requestId) return;
    currentPath.value = typeof response.path === 'string' ? response.path : '';
    parentPath.value = typeof response.parent === 'string' ? response.parent : '';
    pathInput.value = currentPath.value;
    entries.value = parseEntries(response.entries);
    if (directoriesPickable.value) selection.value = currentPath.value;
  } catch {
    if (id !== requestId) return;
    entries.value = [];
    failed.value = true;
  } finally {
    if (id === requestId) loading.value = false;
  }
}

function selectEntry(entry: BrowseEntry): void {
  if (entry.type === 'directory') void load(entry.path);
  else selection.value = entry.path;
}

function close(): void {
  emit('close');
}

function pick(): void {
  if (!selection.value) return;
  emit('pick', selection.value);
  emit('close');
}

onMounted(async () => {
  returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  dialog.value?.showModal();
  if (!directoriesPickable.value) selection.value = props.initialPath;
  await load(props.initialPath);
  await nextTick();
  dialog.value?.querySelector<HTMLElement>('[data-browse-path]')?.focus();
});

onBeforeUnmount(() => {
  if (dialog.value?.open) dialog.value.close();
  if (returnFocus?.isConnected) returnFocus.focus();
});
</script>

<template>
  <dialog
    ref="dialog"
    class="host-picker"
    aria-labelledby="host-picker-title"
    @cancel.prevent="close"
    @click="$event.target === $event.currentTarget && close()"
  >
    <div class="host-picker__panel">
      <div class="host-picker__heading">
        <h3 id="host-picker-title">{{ title }}</h3>
        <AppButton
          icon="x"
          icon-only
          variant="tertiary"
          :label="t('_common.close')"
          @click="close"
        />
      </div>

      <label class="vs-field">
        <span class="vs-field__label">{{ t('ui.hostPicker.folder') }}</span>
        <input
          v-model="pathInput"
          class="vs-input monospace"
          type="text"
          data-browse-path
          @keydown.enter.prevent="load(pathInput)"
        />
      </label>

      <div class="host-picker__toolbar">
        <AppButton
          variant="tertiary"
          size="compact"
          icon="chevron-left"
          :label="t('ui.hostPicker.parent')"
          :disabled="!parentPath || parentPath === currentPath"
          @click="load(parentPath)"
        />
        <span class="host-picker__current monospace">
          {{ currentPath || t('ui.hostPicker.computer') }}
        </span>
        <AppButton
          variant="tertiary"
          size="compact"
          icon="refresh"
          :label="t('ui.hostPicker.refresh')"
          :busy="loading"
          @click="load(currentPath)"
        />
      </div>

      <p v-if="failed" class="host-picker__error" role="alert">
        {{ t('ui.hostPicker.failed') }}
      </p>
      <p v-else-if="loading" class="host-picker__state" role="status">
        {{ t('ui.hostPicker.loading') }}
      </p>
      <p v-else-if="!entries.length" class="host-picker__state">
        {{ t('ui.hostPicker.empty') }}
      </p>
      <div v-else class="host-picker__entries" role="listbox" :aria-label="title">
        <button
          v-for="entry in entries"
          :key="entry.path"
          type="button"
          class="host-picker__entry"
          :class="{ 'host-picker__entry--selected': selection === entry.path }"
          role="option"
          :aria-selected="selection === entry.path"
          @click="selectEntry(entry)"
        >
          <UiIcon
            class="host-picker__entry-icon"
            :name="entry.type === 'directory' ? 'library' : 'logs'"
            :size="16"
          />
          <span class="host-picker__entry-name">{{ entry.name }}</span>
        </button>
      </div>

      <p v-if="selection" class="host-picker__selected monospace">{{ selection }}</p>
      <div class="host-picker__actions">
        <AppButton variant="tertiary" :label="t('_common.cancel')" @click="close" />
        <AppButton
          variant="primary"
          icon="check"
          :label="t('ui.hostPicker.select')"
          :disabled="loading || failed || !selection"
          @click="pick"
        />
      </div>
    </div>
  </dialog>
</template>

<style scoped>
.host-picker {
  width: min(50rem, calc(100vw - 2rem));
  max-width: 100%;
  padding: 0;
  border: 0;
  border-radius: var(--vs-radius-card);
  background: var(--vs-color-bg-surface);
  color: var(--vs-color-text-primary);
  box-shadow: var(--vs-shadow-overlay);
}

.host-picker::backdrop {
  background: rgb(0 0 0 / 45%);
}

.host-picker__panel {
  display: grid;
  max-height: min(42rem, calc(100vh - 2rem));
  gap: var(--vs-space-16);
  padding: var(--vs-space-20);
  overflow: auto;
}

.host-picker__heading,
.host-picker__toolbar,
.host-picker__actions {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--vs-space-8);
}

.host-picker__heading h3 {
  margin: 0;
  font-size: var(--vs-type-size-section);
}

.host-picker__current {
  min-width: 0;
  flex: 1;
  overflow-wrap: anywhere;
  color: var(--vs-color-text-secondary);
  font-size: var(--vs-type-size-helper);
  text-align: center;
}

.host-picker__entries {
  display: grid;
  max-height: 18rem;
  overflow: auto;
  border: var(--vs-border-width) solid var(--vs-color-border-subtle);
  border-radius: var(--vs-radius-control);
}

.host-picker__entry {
  display: flex;
  width: 100%;
  align-items: center;
  gap: var(--vs-space-8);
  padding: var(--vs-space-8) var(--vs-space-12);
  border: 0;
  border-bottom: var(--vs-border-width) solid var(--vs-color-border-subtle);
  background: var(--vs-color-bg-surface);
  color: var(--vs-color-text-primary);
  text-align: start;
  cursor: pointer;
}

.host-picker__entry:last-child {
  border-bottom: 0;
}

.host-picker__entry:hover,
.host-picker__entry:focus-visible,
.host-picker__entry--selected {
  background: var(--vs-color-bg-subtle);
}

.host-picker__entry-icon {
  flex: 0 0 auto;
  color: var(--vs-color-accent-default);
}

.host-picker__entry-name {
  min-width: 0;
  overflow-wrap: anywhere;
}

.host-picker__selected,
.host-picker__state,
.host-picker__error {
  margin: 0;
  font-size: var(--vs-type-size-helper);
  line-height: var(--vs-type-line-height-metadata);
  overflow-wrap: anywhere;
}

.host-picker__selected,
.host-picker__state {
  color: var(--vs-color-text-secondary);
}

.host-picker__error {
  color: var(--vs-color-status-danger);
}

@media (max-width: 767px) {
  .host-picker {
    width: calc(100vw - 1rem);
  }

  .host-picker__panel {
    padding: var(--vs-space-16);
  }

  .host-picker__current {
    order: -1;
    flex-basis: 100%;
    text-align: start;
  }

  .host-picker__toolbar {
    flex-wrap: wrap;
  }
}
</style>
