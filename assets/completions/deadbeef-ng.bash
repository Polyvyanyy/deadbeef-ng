_deadbeef_ng()
{
    local current previous
    current=${COMP_WORDS[COMP_CWORD]}
    previous=${COMP_WORDS[COMP_CWORD-1]:-}
    local choices
    case "$previous" in
        --output) choices='pipewire alsa null' ;;
        --shuffle) choices='off tracks albums folders random all-playlists' ;;
        --repeat) choices='off track album playlist' ;;
        --device|--remote-bind|--select-playlist|--playlist|--remove-from-queue|--nowplaying-tf|--volume|--seek)
            return ;;
        --portable)
            mapfile -t COMPREPLY < <(compgen -d -- "$current")
            return ;;
        --remote-token-file)
            mapfile -t COMPREPLY < <(compgen -f -- "$current")
            return ;;
    esac
    if [[ -n $choices ]]; then
        mapfile -t COMPREPLY < <(compgen -W "$choices" -- "$current")
    elif [[ $current == --portable=* ]]; then
        mapfile -t COMPREPLY < <(compgen -d -P '--portable=' -- "${current#*=}")
    elif [[ $current == -* ]]; then
        local options='-h --help --version --headless --daemon --portable --output --device --probe-audio --queue --enqueue --playlist --select-playlist --active-playlist --remove-from-queue --play --pause --play-pause --toggle-pause --stop --start-stop --resume-if-paused --next --prev --shuffle --repeat --status --nowplaying --nowplaying-tf --volume --seek --raise --hide --toggle-window --quit --remote-api --remote-token-file --remote-bind'
        mapfile -t COMPREPLY < <(compgen -W "$options" -- "$current")
    fi
}
complete -o default -F _deadbeef_ng deadbeef-ng
